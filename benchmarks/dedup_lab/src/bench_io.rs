//! 去重后读写性能与 extent 碎片化衰减基准测试。

use crate::refs::{duplicate_extents, get_cluster_size, query_path_extents};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::Instant,
};

#[derive(Debug, Serialize)]
pub struct IoBenchEntry {
    pub label: String,
    pub file_size_bytes: u64,
    pub extent_count: u64,
    pub seq_read_mb_s: f64,
    pub rand4k_read_iops: f64,
    pub cow_write_1mb_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct IoBenchReport {
    pub sandbox_dir: String,
    pub entries: Vec<IoBenchEntry>,
}

fn measure_file_io(path: &Path, label: &str) -> io::Result<IoBenchEntry> {
    let ext = query_path_extents(path)?;
    let size = ext.logical_bytes;

    // 1. 顺序读（使用 FILE_FLAG_NO_BUFFERING = 0x20000000 绕过页缓存测真实磁盘/ReFS 映射开销）
    let mut seq_buf = vec![0u8; 1024 * 1024];
    let t_seq = Instant::now();
    {
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(0x2000_0000) // FILE_FLAG_NO_BUFFERING
            .open(path)?;
        let mut total = 0u64;
        while total < size {
            let n = f.read(&mut seq_buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
        }
    }
    let seq_secs = t_seq.elapsed().as_secs_f64().max(1e-6);
    let seq_read_mb_s = (size as f64 / (1024.0 * 1024.0)) / seq_secs;

    // 2. 随机 4 KiB 读（2000 次，NO_BUFFERING）
    let ops = 2000u64;
    let total_4k = (size / 4096).max(1);
    let mut blk = vec![0u8; 4096];
    let mut state = 0x1234_5678_9abc_def0u64;
    let t_rand = Instant::now();
    {
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(0x2000_0000)
            .open(path)?;
        for _ in 0..ops {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let off = (state % total_4k) * 4096;
            f.seek(SeekFrom::Start(off))?;
            f.read_exact(&mut blk)?;
        }
    }
    let rand_secs = t_rand.elapsed().as_secs_f64().max(1e-6);
    let rand4k_read_iops = ops as f64 / rand_secs;

    // 3. COW 写入 1 MiB（256 个随机分布的 4 KiB 写入 + sync_all，触发真实 allocate-on-write）
    let t_cow = Instant::now();
    {
        let mut f = OpenOptions::new().read(true).write(true).open(path)?;
        let patch = vec![0xCDu8; 4096];
        for i in 0..256u64 {
            let off = ((i * 197) % total_4k) * 4096;
            f.seek(SeekFrom::Start(off))?;
            f.write_all(&patch)?;
        }
        f.sync_all()?;
    }
    let cow_write_1mb_ms = t_cow.elapsed().as_secs_f64() * 1000.0;

    Ok(IoBenchEntry {
        label: label.to_string(),
        file_size_bytes: size,
        extent_count: ext.extent_count,
        seq_read_mb_s,
        rand4k_read_iops,
        cow_write_1mb_ms,
    })
}

pub fn run_io_bench(sandbox: &Path) -> io::Result<IoBenchReport> {
    let dir = sandbox.join("io_fragmentation_bench");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let cluster = get_cluster_size(&dir)?;
    let size = 32 * 1024 * 1024usize; // 32 MiB

    // 准备 4 个独立的 32 MiB 源文件，用于制造跨源拼接的碎片化文件
    let mut sources = Vec::new();
    for s in 0..4usize {
        let p = dir.join(format!("pool_src_{s}.bin"));
        let mut f = File::create(&p)?;
        let chunk = vec![0x20 + s as u8; 1024 * 1024];
        for _ in 0..32 {
            f.write_all(&chunk)?;
        }
        f.sync_all()?;
        sources.push(p);
    }

    // 1. 连续独立文件（基线）
    let f_contig = dir.join("test_contiguous.bin");
    fs::copy(&sources[0], &f_contig)?;

    // 2. 方案 A 整文件去重后的文件（完整单段克隆，无额外碎片）
    let f_scheme_a = dir.join("test_scheme_a_whole.bin");
    fs::copy(&sources[0], &f_scheme_a)?;
    {
        let fa = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&sources[0])?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&f_scheme_a)?;
        duplicate_extents(&fa, &fb, 0, 0, size as u64)?;
        fb.sync_all()?;
    }

    // 3. 方案 B 64 KiB 固定块跨源交错去重（512 extents）
    let f_scheme_b64k = dir.join("test_scheme_b_64k_frag.bin");
    fs::copy(&sources[0], &f_scheme_b64k)?;
    {
        let fsrcs: Vec<File> = sources
            .iter()
            .map(|p| OpenOptions::new().read(true).share_mode(1).open(p))
            .collect::<io::Result<_>>()?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&f_scheme_b64k)?;
        let blk = 64 * 1024u64;
        for i in 0..(size as u64 / blk) {
            let sidx = (i as usize) % fsrcs.len();
            duplicate_extents(&fsrcs[sidx], &fb, i * blk, i * blk, blk)?;
        }
        fb.sync_all()?;
    }

    // 4. 方案 B 4 KiB 固定块跨源交错去重（8192 extents——模拟最坏碎片化场景！）
    let f_scheme_b4k = dir.join("test_scheme_b_4k_frag.bin");
    fs::copy(&sources[0], &f_scheme_b4k)?;
    {
        let fsrcs: Vec<File> = sources
            .iter()
            .map(|p| OpenOptions::new().read(true).share_mode(1).open(p))
            .collect::<io::Result<_>>()?;
        let fb = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&f_scheme_b4k)?;
        let blk = cluster; // 4096
        for i in 0..(size as u64 / blk) {
            let sidx = (i as usize) % fsrcs.len();
            duplicate_extents(&fsrcs[sidx], &fb, i * blk, i * blk, blk)?;
        }
        fb.sync_all()?;
    }

    let entries = vec![
        measure_file_io(&f_contig, "baseline_contiguous_32mb")?,
        measure_file_io(&f_scheme_a, "scheme_a_whole_file_cloned_32mb")?,
        measure_file_io(&f_scheme_b64k, "scheme_b_64k_interleaved_32mb")?,
        measure_file_io(&f_scheme_b4k, "scheme_b_4k_interleaved_32mb")?,
    ];

    let _ = fs::remove_dir_all(&dir);
    Ok(IoBenchReport {
        sandbox_dir: sandbox.to_string_lossy().to_string(),
        entries,
    })
}
