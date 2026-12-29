mod bench_io;
mod concurrency;
mod probe;
mod refs;
mod schemes;

use schemes::{
    AnalyzeReport, run_incremental_index_bench, run_scheme_a, run_scheme_b, run_scheme_c,
    scan_inventory,
};
use std::{path::PathBuf, process::ExitCode, thread, time::Duration};

fn usage() {
    eprintln!(
        "用法:
  yugfs-dedup-lab probe-refs <sandbox_dir>
  yugfs-dedup-lab concurrency <sandbox_dir>
  yugfs-dedup-lab bench-io <sandbox_dir>
  yugfs-dedup-lab analyze [--execute-a] [--execute-b <block_bytes>] [--include-tail] [--blocks 4096,16384,65536] [--cdc-cutoff 8192] [--no-cdc] <root1> [root2 ...]
  yugfs-dedup-lab inc-index <db_path> <pass_name> <root1> [root2 ...]
  yugfs-dedup-lab crash-helper <src> <dst> <marker>"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
        return ExitCode::from(2);
    }

    let res: Result<String, String> = match args[0].as_str() {
        "probe-refs" => {
            if args.len() < 2 {
                usage();
                return ExitCode::from(2);
            }
            probe::run_probe_refs(&PathBuf::from(&args[1]))
                .map_err(|e| e.to_string())
                .and_then(|r| serde_json::to_string_pretty(&r).map_err(|e| e.to_string()))
        }
        "concurrency" => {
            if args.len() < 2 {
                usage();
                return ExitCode::from(2);
            }
            concurrency::run_concurrency_tests(&PathBuf::from(&args[1]))
                .map_err(|e| e.to_string())
                .and_then(|r| serde_json::to_string_pretty(&r).map_err(|e| e.to_string()))
        }
        "bench-io" => {
            if args.len() < 2 {
                usage();
                return ExitCode::from(2);
            }
            bench_io::run_io_bench(&PathBuf::from(&args[1]))
                .map_err(|e| e.to_string())
                .and_then(|r| serde_json::to_string_pretty(&r).map_err(|e| e.to_string()))
        }
        "crash-helper" => {
            if args.len() < 4 {
                return ExitCode::from(2);
            }
            match concurrency::run_crash_helper(
                &PathBuf::from(&args[1]),
                &PathBuf::from(&args[2]),
                &PathBuf::from(&args[3]),
            ) {
                Ok(()) => return ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("crash-helper err: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        "clone-tree" => {
            if args.len() < 3 {
                return ExitCode::from(2);
            }
            clone_tree_cow(&PathBuf::from(&args[1]), &PathBuf::from(&args[2]))
                .map_err(|e| e.to_string())
                .and_then(|r| serde_json::to_string_pretty(&r).map_err(|e| e.to_string()))
        }
        "inc-index" => {
            if args.len() < 4 {
                usage();
                return ExitCode::from(2);
            }
            let db = PathBuf::from(&args[1]);
            let pass = &args[2];
            let roots: Vec<PathBuf> = args[3..].iter().map(PathBuf::from).collect();
            run_incremental_index_bench(&roots, &db, pass)
                .map_err(|e| e.to_string())
                .and_then(|r| serde_json::to_string_pretty(&r).map_err(|e| e.to_string()))
        }
        "analyze" => {
            let mut execute_a = false;
            let mut execute_b_size: Option<u64> = None;
            let mut include_tail = false;
            let mut blocks: Vec<u64> = vec![4096, 16384, 65536];
            let mut cdc_cutoff = 8192u64;
            let mut run_cdc = true;
            let mut roots: Vec<PathBuf> = Vec::new();

            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--execute-a" => execute_a = true,
                    "--include-tail" => include_tail = true,
                    "--no-cdc" => run_cdc = false,
                    "--execute-b" => {
                        i += 1;
                        if i < args.len() {
                            execute_b_size = args[i].parse().ok();
                        }
                    }
                    "--blocks" => {
                        i += 1;
                        if i < args.len() {
                            if args[i] == "none" {
                                blocks.clear();
                            } else {
                                blocks = args[i]
                                    .split(',')
                                    .filter_map(|s| s.parse::<u64>().ok())
                                    .collect();
                            }
                        }
                    }
                    "--cdc-cutoff" => {
                        i += 1;
                        if i < args.len() {
                            if let Ok(v) = args[i].parse::<u64>() {
                                cdc_cutoff = v;
                            }
                        }
                    }
                    other => roots.push(PathBuf::from(other)),
                }
                i += 1;
            }
            if roots.is_empty() {
                usage();
                return ExitCode::from(2);
            }

            (|| -> Result<String, String> {
                let (files, baseline_before) = scan_inventory(&roots).map_err(|e| e.to_string())?;
                let cluster = baseline_before.cluster_bytes;
                let scheme_a = run_scheme_a(&files, cluster, execute_a, include_tail);
                let scheme_a_ref = if include_tail {
                    scheme_a.reclaimable_physical_with_tail_cluster_bytes
                } else {
                    scheme_a.reclaimable_physical_aligned_bytes
                };
                let mut scheme_b_list = Vec::new();
                for &bs in &blocks {
                    let exec_this = execute_b_size == Some(bs);
                    scheme_b_list.push(run_scheme_b(&files, cluster, bs, scheme_a_ref, exec_this));
                }
                let scheme_c = if run_cdc {
                    Some(run_scheme_c(&files, cluster, cdc_cutoff))
                } else {
                    None
                };

                let (baseline_after, vol_delta) = if execute_a || execute_b_size.is_some() {
                    thread::sleep(Duration::from_millis(300));
                    let (_, after) = scan_inventory(&roots).map_err(|e| e.to_string())?;
                    let delta =
                        after.volume_free_bytes as i64 - baseline_before.volume_free_bytes as i64;
                    (Some(after), Some(delta))
                } else {
                    (None, None)
                };

                let report = AnalyzeReport {
                    roots: roots
                        .iter()
                        .map(|p| p.to_string_lossy().to_string())
                        .collect(),
                    baseline_before,
                    scheme_a,
                    scheme_b_list,
                    scheme_c,
                    baseline_after,
                    post_dedup_volume_reclaimed_bytes: vol_delta,
                };
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
            })()
        }
        _ => {
            usage();
            return ExitCode::from(2);
        }
    };

    match res {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// 同卷 ReFS COW 块克隆整棵目录树（自动将源内多硬链接拆分为独立 CoW 克隆文件，匹配 YuGFS Cargo 继承语义）。
fn clone_tree_cow(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> std::io::Result<serde_json::Value> {
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Instant;
    let t0 = Instant::now();
    fs::create_dir_all(dst)?;
    let cluster = refs::get_cluster_size(dst)?;
    let mut files_count = 0u64;
    let mut cloned_bytes = 0u64;
    let mut copied_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];

    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src).unwrap();
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)?;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        let mut fa = OpenOptions::new()
            .read(true)
            .share_mode(0x7)
            .open(entry.path())?;
        let basic = refs::get_basic_info(&fa)?;
        let len = fa.metadata()?.len();
        let is_sparse = (basic.FileAttributes & 0x200) != 0;
        let mut fb = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&target)?;
        if len > 0 || is_sparse {
            let _ = refs::set_sparse(&fb, true);
        }
        fb.set_len(len)?;
        let aligned = (len / cluster) * cluster;
        let mut off = 0u64;
        let mut cloned_ok = true;
        while off < aligned {
            let chunk = (aligned - off).min(1024 * 1024 * 1024);
            if refs::duplicate_extents(&fa, &fb, off, off, chunk).is_err() {
                cloned_ok = false;
                break;
            }
            off += chunk;
        }
        if cloned_ok {
            cloned_bytes += aligned;
            if aligned < len {
                fa.seek(SeekFrom::Start(aligned))?;
                fb.seek(SeekFrom::Start(aligned))?;
                let mut rem = len - aligned;
                while rem > 0 {
                    let n = rem.min(buf.len() as u64) as usize;
                    fa.read_exact(&mut buf[..n])?;
                    fb.write_all(&buf[..n])?;
                    rem -= n as u64;
                    copied_bytes += n as u64;
                }
            }
        } else {
            fa.seek(SeekFrom::Start(0))?;
            fb.seek(SeekFrom::Start(0))?;
            let mut rem = len;
            while rem > 0 {
                let n = rem.min(buf.len() as u64) as usize;
                fa.read_exact(&mut buf[..n])?;
                fb.write_all(&buf[..n])?;
                rem -= n as u64;
                copied_bytes += n as u64;
            }
        }
        if len > 0 && !is_sparse {
            let _ = refs::set_sparse(&fb, false);
        }
        let _ = refs::set_basic_info(&fb, &basic);
        files_count += 1;
    }
    Ok(serde_json::json!({
        "files": files_count,
        "cloned_bytes": cloned_bytes,
        "copied_bytes": copied_bytes,
        "elapsed_ms": t0.elapsed().as_millis(),
    }))
}
