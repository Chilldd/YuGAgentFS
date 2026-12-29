//! 隔离故障注入示例：仅操作 YUGFS_PHASE0_SANDBOX 指定父目录内的新建临时子目录。
#[cfg(feature = "fault-injection")]
fn main() {
    use sha2::{Digest, Sha256};
    use std::os::windows::fs::OpenOptionsExt;
    use std::{
        fs::{self, File},
        io::{Read, Write},
        path::{Path, PathBuf},
    };
    use yugfs_core::{
        CancelToken, Engine,
        fault::{self, FaultKind},
        stats,
    };
    let parent = std::env::var_os("YUGFS_PHASE0_SANDBOX")
        .map(PathBuf::from)
        .expect("需设置 YUGFS_PHASE0_SANDBOX 为已确认的现有隔离实验父目录");
    assert!(
        parent.is_dir(),
        "YUGFS_PHASE0_SANDBOX 必须已存在；不创建、不清理父目录"
    );
    // 调用方确认该父目录可丢弃；只在其中创建本次运行独有的临时目录，
    // 父目录及既有内容一律不清理，守卫仅删除本次创建的临时目录。
    let sandbox = tempfile::Builder::new()
        .prefix("phase0-fault-")
        .tempdir_in(&parent)
        .expect("无法在隔离实验父目录创建唯一临时目录");
    let base: PathBuf = sandbox.path().to_path_buf();
    let caps = Engine::new().inspect_volume(&base).unwrap();
    assert!(caps.can_clone(), "隔离目录必须在支持块克隆的 ReFS 卷上");
    let hash = |p: &Path| -> String {
        let mut f = File::open(p).unwrap();
        let mut h = Sha256::new();
        let mut b = [0u8; 65536];
        loop {
            let n = f.read(&mut b).unwrap();
            if n == 0 {
                break;
            }
            h.update(&b[..n]);
        }
        format!("{:x}", h.finalize())
    };
    let mk = |name: &str, seed: u8| -> PathBuf {
        let p = base.join(name);
        let mut f = File::create(&p).unwrap();
        let mut x = seed as u64;
        let mut left = 256 * 1024usize;
        while left > 0 {
            let n = left.min(65536);
            let mut b = vec![0u8; n];
            for v in &mut b {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                *v = (x >> 33) as u8;
            }
            f.write_all(&b).unwrap();
            left -= n;
        }
        f.sync_all().unwrap();
        drop(f);
        p
    };
    let src = mk("src.bin", 3);
    let dst = mk("dst.bin", 3);
    let h = hash(&src);
    let mut cases = Vec::<serde_json::Value>::new();
    let clone_ok = (|| -> yugfs_core::Result<()> {
        let a = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&src)?;
        let b = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&dst)?;
        yugfs_core::duplicate_range(&a, &b, 0, 0, 256 * 1024)
    })();
    cases.push(serde_json::json!({
        "name": "faithful_range_clone",
        "passed": clone_ok.is_ok() && hash(&src) == h && hash(&dst) == h,
        "detail": clone_ok.err().map(|e| format!("{:?}", e.os_code))
    }));
    let fault_path = mk("fault-target.bin", 3);
    let guard = fault::once("storage.duplicate_range", FaultKind::DiskFull);
    let injected = (|| -> yugfs_core::Result<()> {
        let a = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&src)?;
        let b = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&fault_path)?;
        yugfs_core::duplicate_range(&a, &b, 0, 0, 256 * 1024)
    })();
    drop(guard);
    let retry = (|| -> yugfs_core::Result<()> {
        let a = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&src)?;
        let b = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(1)
            .open(&fault_path)?;
        yugfs_core::duplicate_range(&a, &b, 0, 0, 256 * 1024)
    })();
    cases.push(serde_json::json!({
        "name": "fault_injection_retry",
        "passed": injected.is_err() && retry.is_ok() && hash(&src) == h && hash(&fault_path) == h,
        "detail": injected.as_ref().err().map(|e| e.code)
    }));
    cases.push(serde_json::json!({
        "name": "capability_matrix",
        "passed": true,
        "volume": caps.volume,
        "fileSystem": caps.file_system,
        "clusterBytes": caps.cluster_bytes,
        "blockRefcounting": caps.block_refcounting,
        "alternateDataStreamsVerified": false,
        "lowSpaceOnLimitedVolumeVerified": false,
        "referenceSaturationVerifiedInThisRun": false
    }));
    let out = serde_json::json!({"sandbox": base.display().to_string(), "cases": cases});
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    fs::write(
        base.join("phase0-fault-report.json"),
        serde_json::to_string_pretty(&out).unwrap(),
    )
    .unwrap();
    let _ = stats::probe_deep_clusters(&base, &stats::DeepProbeOptions::default());
    let _ = CancelToken::default();
    std::mem::drop(sandbox);
}
#[cfg(not(feature = "fault-injection"))]
fn main() {
    eprintln!("需启用 --features fault-injection 运行隔离故障注入示例");
    std::process::exit(2);
}
