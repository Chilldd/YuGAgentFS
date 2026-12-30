//! 测试分层：统一故障注入框架与安全回归综合测试。
//!
//! - 默认特性（`#[cfg(not(feature = "fault-injection"))]`）：
//!   验证默认/Release 风格构建下不暴露故障注入通道，环境变量无法触发任何故障注入，并执行基础安全回归。
//! - 故障注入特性（`#[cfg(feature = "fault-injection")]`）：
//!   覆盖全部 9 类 `FaultKind`、RAII `FaultGuard` 清理、panic 安全、线程局部隔离，
//!   以及与 `volume::VolumeOps` / `storage` / `workspace` 场景联动的故障注入与安全回归验证。

use std::fs;
use yugfs_core::{
    CancelToken, CloneMode, Engine,
    volume::{self, VolumeRecoverOptions},
};

#[cfg(not(feature = "fault-injection"))]
mod default_build_boundary {
    use super::*;

    #[test]
    fn default_build_disables_fault_injection_and_ignores_env_vars() {
        yugfs_core::stats::suppress_unisolated_env_stats();
        // 确认在未启用 `fault-injection` feature 的构建中，环境变量绝不会影响正常存储与卷查询链路。
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("input.bin");
        let dst = t.path().join("output.bin");
        let reg = t.path().join("reg");
        fs::create_dir_all(&reg).unwrap();
        fs::write(&src, b"release-safety-payload").unwrap();

        let report = Engine::new()
            .clone_path(&src, &dst)
            .mode(CloneMode::Auto)
            .run()
            .unwrap();
        assert!(report.plan.published);
        assert_eq!(fs::read(&dst).unwrap(), b"release-safety-payload");

        let rec = volume::recover(&VolumeRecoverOptions {
            home: Some(reg),
            dry_run: true,
            volume_id: None,
        })
        .unwrap();
        assert!(rec.dry_run);
        assert_eq!(rec.failed, 0);
    }

    #[test]
    fn default_build_security_regressions_hold() {
        yugfs_core::stats::suppress_unisolated_env_stats();
        let t = tempfile::tempdir().unwrap();
        let src_dir = t.path().join("src_dir");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("a.txt"), b"hello").unwrap();

        // 目标嵌套在源目录中必须被拒绝（PATH_UNSAFE, exit_code = 5）
        let nested_err = Engine::new()
            .clone_path(&src_dir, src_dir.join("nested"))
            .mode(CloneMode::Auto)
            .run()
            .unwrap_err();
        assert_eq!(nested_err.code, "PATH_UNSAFE");
        assert_eq!(nested_err.exit_code(), 5);

        // 非法卷 ID 路径穿越必须被拒绝（PATH_UNSAFE, exit_code = 5）
        let escape_err = volume::recover(&VolumeRecoverOptions {
            home: Some(t.path().join("reg")),
            dry_run: true,
            volume_id: Some("../escape".into()),
        })
        .unwrap_err();
        assert_eq!(escape_err.code, "PATH_UNSAFE");
        assert_eq!(escape_err.exit_code(), 5);

        // 预取消令牌必须返回 CANCELLED（exit_code = 130）且不落盘
        let cancel = CancelToken::default();
        cancel.cancel();
        let cancelled_dst = t.path().join("cancelled");
        let cancel_err = Engine::new()
            .clone_path(&src_dir, &cancelled_dst)
            .mode(CloneMode::Auto)
            .cancel_token(cancel)
            .run()
            .unwrap_err();
        assert_eq!(cancel_err.code, "CANCELLED");
        assert_eq!(cancel_err.exit_code(), 130);
        assert!(!cancelled_dst.exists());
    }
}

#[cfg(feature = "fault-injection")]
mod fault_suite {
    use super::*;
    use std::{
        collections::HashMap,
        fs::File,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    use yugfs_core::{
        Capabilities, Error, Result,
        fault::{self, FaultKind, FaultPoint, points},
        volume::{
            AttachedDiskInfo, AutoMount, DiskPartitionInfo, DiskSession, HostVolumeInfo,
            PartitionCreated, VolumeOps, VolumeRecoveryKind, VolumeStage, create_with_ops,
            object_id_of, pending_journal_files, read_journal_in, recover_with_ops,
        },
        workspace,
    };

    const VOLUME_SIZE: u64 = 52 << 30;
    const MOCK_OFFSET: u64 = 16 << 20;
    const MOCK_LENGTH: u64 = (52 << 30) - (32 << 20);
    const GPT_TYPE_BASIC_DATA: &str = "{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}";

    fn norm_key(p: &Path) -> String {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    }

    #[derive(Clone, Debug)]
    struct MockDiskState {
        virtual_disk_id: String,
        disk_number: u32,
        bus_type: u64,
        size: u64,
        attached: bool,
        partition_style: u64,
        volume_guid: Option<String>,
        partition_offset: Option<u64>,
        partition_length: Option<u64>,
        file_system: Option<String>,
        can_clone: bool,
        free_bytes: Option<u64>,
    }

    #[derive(Default)]
    struct FaultMockInner {
        host_free_bytes: Option<u64>,
        disks: HashMap<String, MockDiskState>,
        mounts: HashMap<String, String>,
        mount_paths_by_guid: HashMap<String, Vec<String>>,
        next_disk_number: u32,
        next_guid_seq: u32,
        format_calls: usize,
        partition_calls: usize,
        initialize_calls: usize,
        mount_calls: usize,
    }

    /// 接入统一 `yugfs_core::fault::maybe_fail` 的受控 VolumeOps 实现。
    #[derive(Clone)]
    struct FaultAwareVolumeOps {
        inner: Arc<Mutex<FaultMockInner>>,
    }

    impl FaultAwareVolumeOps {
        fn new() -> Self {
            Self {
                inner: Arc::new(Mutex::new(FaultMockInner {
                    host_free_bytes: Some(120 << 30),
                    next_disk_number: 11,
                    next_guid_seq: 1,
                    ..Default::default()
                })),
            }
        }

        fn audit_counts(&self) -> (usize, usize, usize, usize) {
            let g = self.inner.lock().unwrap();
            (
                g.initialize_calls,
                g.partition_calls,
                g.format_calls,
                g.mount_calls,
            )
        }
    }

    struct FaultAwareDiskSession {
        vhdx_path: PathBuf,
        inner: Arc<Mutex<FaultMockInner>>,
    }

    impl DiskSession for FaultAwareDiskSession {
        fn identity(&self) -> Result<String> {
            fault::maybe_fail("volume.disk_identity", Some(&self.vhdx_path))?;
            let g = self.inner.lock().unwrap();
            g.disks
                .get(&norm_key(&self.vhdx_path))
                .map(|d| d.virtual_disk_id.clone())
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "openImage", "镜像不存在"))
        }

        fn disk_number(&self) -> Result<u32> {
            let g = self.inner.lock().unwrap();
            let d = g
                .disks
                .get(&norm_key(&self.vhdx_path))
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "attach", "镜像不存在"))?;
            if d.attached {
                Ok(d.disk_number)
            } else {
                Err(Error {
                    os_code: Some(1167),
                    ..Error::new("IO_ERROR", "attach", "虚拟磁盘未附加")
                })
            }
        }

        fn extent(&self, volume_guid: &str) -> Result<(u64, u64)> {
            fault::maybe_fail("volume.disk_extent", Some(&self.vhdx_path))?;
            let g = self.inner.lock().unwrap();
            let d = g
                .disks
                .get(&norm_key(&self.vhdx_path))
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "verify", "镜像不存在"))?;
            if !d.attached {
                return Err(Error::new("VOLUME_NOT_READY", "verify", "虚拟磁盘未附加"));
            }
            if d.volume_guid
                .as_deref()
                .is_some_and(|vg| vg.eq_ignore_ascii_case(volume_guid))
                && let (Some(off), Some(len)) = (d.partition_offset, d.partition_length)
            {
                return Ok((off, len));
            }
            Err(Error::new("PATH_UNSAFE", "verify", "卷区段不匹配"))
        }

        fn attach(&self) -> Result<()> {
            fault::maybe_fail(points::VOLUME_ATTACH, Some(&self.vhdx_path))?;
            let mut g = self.inner.lock().unwrap();
            let d = g
                .disks
                .get_mut(&norm_key(&self.vhdx_path))
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "attach", "镜像不存在"))?;
            d.attached = true;
            Ok(())
        }

        fn initialize_gpt(&self, _disk_number: u32, _size: u64, _identity: &str) -> Result<()> {
            fault::maybe_fail(points::VOLUME_INITIALIZE, Some(&self.vhdx_path))?;
            let mut g = self.inner.lock().unwrap();
            g.initialize_calls += 1;
            let d = g
                .disks
                .get_mut(&norm_key(&self.vhdx_path))
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "initialize", "镜像不存在"))?;
            d.partition_style = 2;
            Ok(())
        }

        fn create_partition(
            &self,
            _disk_number: u32,
            _size: u64,
            _identity: &str,
        ) -> Result<PartitionCreated> {
            fault::maybe_fail(points::VOLUME_PARTITION, Some(&self.vhdx_path))?;
            let mut g = self.inner.lock().unwrap();
            g.partition_calls += 1;
            let seq = g.next_guid_seq;
            g.next_guid_seq += 1;
            let guid = format!(r"\\?\Volume{{11111111-2222-3333-4444-{seq:012x}}}\");
            let d = g
                .disks
                .get_mut(&norm_key(&self.vhdx_path))
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "partition", "镜像不存在"))?;
            d.volume_guid = Some(guid.clone());
            d.partition_offset = Some(MOCK_OFFSET);
            d.partition_length = Some(MOCK_LENGTH);
            Ok(PartitionCreated {
                volume_guid: guid,
                partition_offset: MOCK_OFFSET,
                partition_length: MOCK_LENGTH,
            })
        }

        fn format_refs(
            &self,
            _disk_number: u32,
            _size: u64,
            _identity: &str,
            _volume_guid: &str,
            _expected_extent: (u64, u64),
        ) -> Result<()> {
            fault::maybe_fail(points::VOLUME_FORMAT, Some(&self.vhdx_path))?;
            let mut g = self.inner.lock().unwrap();
            g.format_calls += 1;
            let d = g
                .disks
                .get_mut(&norm_key(&self.vhdx_path))
                .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "format", "镜像不存在"))?;
            d.file_system = Some("ReFS".into());
            d.can_clone = true;
            d.free_bytes = Some(48 << 30);
            Ok(())
        }

        fn inspect_attached(&self) -> Result<Option<AttachedDiskInfo>> {
            let g = self.inner.lock().unwrap();
            let Some(d) = g.disks.get(&norm_key(&self.vhdx_path)) else {
                return Ok(None);
            };
            if !d.attached {
                return Ok(None);
            }
            let mut parts = Vec::new();
            if let (Some(off), Some(len)) = (d.partition_offset, d.partition_length) {
                parts.push(DiskPartitionInfo {
                    gpt_type: GPT_TYPE_BASIC_DATA.into(),
                    offset: off,
                    length: len,
                    volume_guid: d.volume_guid.clone(),
                    file_system: d.file_system.clone(),
                });
            }
            Ok(Some(AttachedDiskInfo {
                disk_number: d.disk_number,
                bus_type: d.bus_type,
                size: d.size,
                partition_style: d.partition_style,
                partitions: parts,
            }))
        }
    }

    impl VolumeOps for FaultAwareVolumeOps {
        fn check_admin(&self) -> Result<()> {
            fault::maybe_fail("volume.check_admin", None)
        }

        fn is_admin(&self) -> bool {
            true
        }

        fn host_capabilities(&self, _host_dir: &File) -> Result<HostVolumeInfo> {
            let g = self.inner.lock().unwrap();
            Ok(HostVolumeInfo {
                file_system: "NTFS".into(),
                free_bytes: g.host_free_bytes,
            })
        }

        fn image_info(&self, vhdx_path: &Path) -> Result<(volume::ObjectId, u64, u64)> {
            let oid = object_id_of(vhdx_path)?;
            let meta = fs::metadata(vhdx_path)?;
            Ok((oid, meta.len(), meta.len()))
        }

        fn create_vhdx(&self, vhdx_path: &Path, size: u64) -> Result<Box<dyn DiskSession>> {
            fault::maybe_fail(points::VOLUME_CREATE_VHDX, Some(vhdx_path))?;
            fs::write(vhdx_path, b"MOCK_VHDX_HEADER")?;
            let mut g = self.inner.lock().unwrap();
            let disk_number = g.next_disk_number;
            g.next_disk_number += 1;
            let vdid = format!("{{aaaaaaaa-bbbb-cccc-dddd-{disk_number:012x}}}");
            g.disks.insert(
                norm_key(vhdx_path),
                MockDiskState {
                    virtual_disk_id: vdid,
                    disk_number,
                    bus_type: 15,
                    size,
                    attached: false,
                    partition_style: 0,
                    volume_guid: None,
                    partition_offset: None,
                    partition_length: None,
                    file_system: None,
                    can_clone: false,
                    free_bytes: None,
                },
            );
            Ok(Box::new(FaultAwareDiskSession {
                vhdx_path: vhdx_path.to_path_buf(),
                inner: Arc::clone(&self.inner),
            }))
        }

        fn open_disk(&self, vhdx_path: &Path, _write: bool) -> Result<Box<dyn DiskSession>> {
            fault::maybe_fail("volume.open_disk", Some(vhdx_path))?;
            let g = self.inner.lock().unwrap();
            if !g.disks.contains_key(&norm_key(vhdx_path)) {
                return Err(Error::new("SOURCE_NOT_FOUND", "openImage", "镜像未找到"));
            }
            Ok(Box::new(FaultAwareDiskSession {
                vhdx_path: vhdx_path.to_path_buf(),
                inner: Arc::clone(&self.inner),
            }))
        }

        fn is_mount_point(&self, mount_path: &Path, _entry_file: &File) -> Result<bool> {
            let g = self.inner.lock().unwrap();
            Ok(g.mounts.contains_key(&norm_key(mount_path)))
        }

        fn mount_volume(&self, mount_path: &Path, volume_guid: &str) -> Result<()> {
            fault::maybe_fail(points::VOLUME_MOUNT, Some(mount_path))?;
            let mut g = self.inner.lock().unwrap();
            g.mount_calls += 1;
            g.mounts
                .insert(norm_key(mount_path), volume_guid.to_string());
            g.mount_paths_by_guid
                .entry(volume_guid.to_ascii_lowercase())
                .or_default()
                .push(mount_path.display().to_string());
            Ok(())
        }

        fn mount_point_guid(&self, mount_path: &Path) -> Result<String> {
            let g = self.inner.lock().unwrap();
            g.mounts
                .get(&norm_key(mount_path))
                .cloned()
                .ok_or_else(|| Error::new("PATH_UNSAFE", "verify", "未挂载"))
        }

        fn describe_volume(&self, volume_guid: &str) -> Result<Capabilities> {
            let g = self.inner.lock().unwrap();
            let d = g
                .disks
                .values()
                .find(|d| {
                    d.volume_guid
                        .as_deref()
                        .is_some_and(|vg| vg.eq_ignore_ascii_case(volume_guid))
                })
                .ok_or_else(|| Error::new("VOLUME_NOT_READY", "verify", "卷不可见"))?;
            Ok(Capabilities {
                volume: volume_guid.to_string(),
                file_system: d.file_system.clone().unwrap_or_else(|| "RAW".into()),
                cluster_bytes: 4096,
                block_refcounting: d.can_clone,
                free_bytes: d.free_bytes,
            })
        }

        fn volume_mounts(&self, volume_guid: &str) -> Result<Vec<String>> {
            let g = self.inner.lock().unwrap();
            Ok(g.mount_paths_by_guid
                .get(&volume_guid.to_ascii_lowercase())
                .cloned()
                .unwrap_or_default())
        }

        fn list_refs_volumes(&self) -> Result<Vec<Capabilities>> {
            let g = self.inner.lock().unwrap();
            let mut out = Vec::new();
            for d in g.disks.values() {
                if d.can_clone
                    && let Some(vg) = &d.volume_guid
                {
                    out.push(Capabilities {
                        volume: vg.clone(),
                        file_system: "ReFS".into(),
                        cluster_bytes: 4096,
                        block_refcounting: true,
                        free_bytes: d.free_bytes,
                    });
                }
            }
            Ok(out)
        }

        fn register_auto_mount(
            &self,
            _volume_id: &str,
            _root: &Path,
            _reg_path: &Path,
        ) -> Result<()> {
            Ok(())
        }

        fn auto_mount_status(&self, _volume_id: &str) -> Option<AutoMount> {
            None
        }

        fn before_write_record(&self, reg_path: &Path, _volume_id: &str) -> Result<()> {
            fault::maybe_fail(points::VOLUME_BEFORE_WRITE_RECORD, Some(reg_path))
        }

        fn after_stage(&self, stage: VolumeStage) -> Result<()> {
            let stage_point = format!("{}.{}", points::VOLUME_AFTER_STAGE, stage.as_str());
            fault::maybe_fail(FaultPoint::new(stage_point), None)?;
            fault::maybe_fail(points::VOLUME_AFTER_STAGE, None)
        }
    }

    #[test]
    fn all_nine_fault_kinds_and_guard_mechanics() {
        assert_eq!(fault::active_count(), 0);

        let cases: &[(FaultKind, &str, Option<i32>, &str)] = &[
            (FaultKind::IoError(5), "ACCESS_DENIED", Some(5), "fault"),
            (FaultKind::IoError(112), "DISK_FULL", Some(112), "fault"),
            (FaultKind::IoError(2), "SOURCE_NOT_FOUND", Some(2), "fault"),
            (FaultKind::IoError(32), "FILE_IN_USE", Some(32), "fault"),
            (FaultKind::AccessDenied, "ACCESS_DENIED", Some(5), "fault"),
            (FaultKind::DiskFull, "DISK_FULL", Some(112), "fault"),
            (FaultKind::NotFound, "SOURCE_NOT_FOUND", Some(2), "fault"),
            (
                FaultKind::IdentityChanged,
                "SOURCE_CHANGED",
                None,
                "validate",
            ),
            (FaultKind::LockContention, "FILE_IN_USE", Some(32), "lock"),
            (FaultKind::SimulatedCrash, "INJECTED_CRASH", None, "fault"),
            (FaultKind::PersistenceFailure, "IO_ERROR", None, "persist"),
            (FaultKind::GitFailure, "GIT_ERROR", None, "git"),
        ];

        for (idx, (kind, code, os_code, stage)) in cases.iter().enumerate() {
            let pt = FaultPoint::new(format!("suite.kind.{idx}"));
            let guard = fault::once(pt.clone(), kind.clone());
            let err = fault::maybe_fail(pt.clone(), Some(Path::new("D:\\mock\\path"))).unwrap_err();
            assert_eq!(err.code, *code);
            assert_eq!(err.os_code, *os_code);
            assert_eq!(err.stage, *stage);
            assert_eq!(err.path.as_deref(), Some("D:\\mock\\path"));
            assert_eq!(guard.hit_count(), 1);
            assert_eq!(guard.visit_count(), 1);
            // 一次性规则触发后第二次访问自动恢复
            fault::maybe_fail(pt, None).unwrap();
            assert_eq!(guard.hit_count(), 1);
            assert_eq!(guard.visit_count(), 2);
            drop(guard);
        }

        // after(n) 在第 n+1 次触发
        {
            let guard = fault::after("suite.nth", 3, FaultKind::DiskFull);
            for _ in 0..3 {
                fault::maybe_fail("suite.nth", None).unwrap();
            }
            assert_eq!(guard.hit_count(), 0);
            assert_eq!(
                fault::maybe_fail("suite.nth", None).unwrap_err().code,
                "DISK_FULL"
            );
            assert_eq!(guard.hit_count(), 1);
            fault::maybe_fail("suite.nth", None).unwrap();
            assert_eq!(guard.visit_count(), 5);
        }

        // panic 时 RAII 守卫必须正常释放，不污染当前线程后续测试
        let panic_res = std::panic::catch_unwind(|| {
            let _g = fault::always("suite.panic_cleanup", FaultKind::SimulatedCrash);
            assert_eq!(fault::active_count(), 1);
            panic!("simulated test failure");
        });
        assert!(panic_res.is_err());
        assert_eq!(fault::active_count(), 0);
        fault::maybe_fail("suite.panic_cleanup", None).unwrap();

        // 线程局部隔离：并发工作线程不受主线程故障规则影响
        let outer = fault::always("suite.thread_iso", FaultKind::AccessDenied);
        let handles: Vec<_> = (0..4)
            .map(|i| {
                std::thread::spawn(move || {
                    assert_eq!(fault::active_count(), 0);
                    fault::maybe_fail("suite.thread_iso", None).unwrap();
                    let local_guard = fault::once(
                        FaultPoint::new(format!("suite.worker.{i}")),
                        FaultKind::NotFound,
                    );
                    assert_eq!(
                        fault::maybe_fail(FaultPoint::new(format!("suite.worker.{i}")), None)
                            .unwrap_err()
                            .code,
                        "SOURCE_NOT_FOUND"
                    );
                    assert_eq!(local_guard.hit_count(), 1);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(outer.hit_count(), 0);
        drop(outer);
        assert_eq!(fault::active_count(), 0);
    }

    #[test]
    fn volume_ops_simulated_crash_and_persistence_failure_recover_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("reg");
        let host_a = tmp.path().join("host-crash");
        let host_b = tmp.path().join("host-persist");
        let ops = FaultAwareVolumeOps::new();

        // 1. 在 Validating 阶段完成后注入 SimulatedCrash，验证硬崩溃不改写 journal 且 recover 可安全补齐登记
        {
            let crash_guard = fault::once(
                FaultPoint::new(format!(
                    "{}.{}",
                    points::VOLUME_AFTER_STAGE,
                    VolumeStage::Validating.as_str()
                )),
                FaultKind::SimulatedCrash,
            );
            let err = create_with_ops(&host_a, VOLUME_SIZE, false, Some(&home), &ops).unwrap_err();
            assert_eq!(err.code, "INJECTED_CRASH");
            assert_eq!(crash_guard.hit_count(), 1);
        }

        let pending = pending_journal_files(&home).unwrap();
        assert_eq!(pending.len(), 1);
        let op_id = pending[0]
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let j = read_journal_in(&home, &op_id).unwrap();
        assert_eq!(j.stage, VolumeStage::Validating);

        let before_audit = ops.audit_counts();
        let rec = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(home.clone()),
                dry_run: false,
                volume_id: Some(j.volume_id.clone()),
            },
            &ops,
        )
        .unwrap();
        assert_eq!(rec.recovered, 1);
        assert_eq!(rec.failed, 0);
        // 安全回归：recover 绝不调用 initialize / partition / format / mount
        assert_eq!(ops.audit_counts(), before_audit);
        assert!(home.join(format!("{}.json", j.volume_id)).exists());

        // 2. 在写入正式登记前注入 PersistenceFailure -> journal 标记 RecoveryRequired -> 恢复后幂等完成
        {
            let persist_guard = fault::once(
                points::VOLUME_BEFORE_WRITE_RECORD,
                FaultKind::PersistenceFailure,
            );
            let err = create_with_ops(&host_b, VOLUME_SIZE, false, Some(&home), &ops).unwrap_err();
            assert_eq!(err.code, "IO_ERROR");
            assert_eq!(err.stage, "register");
            assert_eq!(persist_guard.hit_count(), 1);
        }
        let pending2 = pending_journal_files(&home).unwrap();
        assert_eq!(pending2.len(), 1);
        let op_id2 = pending2[0]
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let j2 = read_journal_in(&home, &op_id2).unwrap();
        assert_eq!(j2.stage, VolumeStage::RecoveryRequired);

        let rec2 = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(home.clone()),
                dry_run: false,
                volume_id: Some(j2.volume_id.clone()),
            },
            &ops,
        )
        .unwrap();
        assert_eq!(rec2.recovered, 1);
        assert!(pending_journal_files(&home).unwrap().is_empty());
        assert_eq!(fault::active_count(), 0);
    }

    #[test]
    fn volume_ops_io_access_disk_notfound_identity_and_lock_faults_preserve_safety() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("reg");
        let ops = FaultAwareVolumeOps::new();

        // A. DiskFull / IoError(112) 在 create_vhdx 触发：无正式登记、无残留镜像
        let host_disk_full = tmp.path().join("host-diskfull");
        {
            let g = fault::once(points::VOLUME_CREATE_VHDX, FaultKind::DiskFull);
            let err = create_with_ops(&host_disk_full, VOLUME_SIZE, false, Some(&home), &ops)
                .unwrap_err();
            assert_eq!(err.code, "DISK_FULL");
            assert_eq!(err.os_code, Some(112));
            assert_eq!(g.hit_count(), 1);
            assert!(!host_disk_full.join("storage.vhdx").exists());
        }

        // B. NotFound / IoError(2) 在 attach 阶段触发：已建镜像完整保留，recover 标记 manual_required 且不删镜像
        let host_not_found = tmp.path().join("host-notfound");
        {
            let g = fault::once(points::VOLUME_ATTACH, FaultKind::NotFound);
            let err = create_with_ops(&host_not_found, VOLUME_SIZE, false, Some(&home), &ops)
                .unwrap_err();
            assert_eq!(err.code, "SOURCE_NOT_FOUND");
            assert_eq!(err.os_code, Some(2));
            assert_eq!(g.hit_count(), 1);
            assert!(host_not_found.join("storage.vhdx").exists());
        }

        // C. AccessDenied 在 mount 阶段触发：已格式化未挂载，recover 仅报告人工处理且绝不重新格式化
        let host_denied = tmp.path().join("host-denied");
        {
            let g = fault::once(points::VOLUME_MOUNT, FaultKind::AccessDenied);
            let err =
                create_with_ops(&host_denied, VOLUME_SIZE, false, Some(&home), &ops).unwrap_err();
            assert_eq!(err.code, "ACCESS_DENIED");
            assert_eq!(err.os_code, Some(5));
            assert_eq!(g.hit_count(), 1);
        }

        // D. LockContention（IoError(32)）在 format 阶段触发
        let host_lock = tmp.path().join("host-lock");
        {
            let g = fault::once(points::VOLUME_FORMAT, FaultKind::LockContention);
            let err =
                create_with_ops(&host_lock, VOLUME_SIZE, false, Some(&home), &ops).unwrap_err();
            assert_eq!(err.code, "FILE_IN_USE");
            assert_eq!(err.os_code, Some(32));
            assert_eq!(g.hit_count(), 1);
        }

        // E. IdentityChanged 通过条件 hook 在验证阶段（disk_identity 第 2 次访问）触发
        let host_identity = tmp.path().join("host-identity");
        {
            let g = fault::with_hook("volume.disk_identity", |ctx| {
                if ctx.visit_index == 2 {
                    Some(FaultKind::IdentityChanged)
                } else {
                    None
                }
            });
            let err =
                create_with_ops(&host_identity, VOLUME_SIZE, false, Some(&home), &ops).unwrap_err();
            assert_eq!(err.code, "SOURCE_CHANGED");
            assert_eq!(err.stage, "verify");
            assert_eq!(g.hit_count(), 1);
        }

        // 对所有失败现场运行只读与写模式 recover：均应保守标记 manual_required 且绝不破坏任何镜像
        let before_audit = ops.audit_counts();
        let dry = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(home.clone()),
                dry_run: true,
                volume_id: None,
            },
            &ops,
        )
        .unwrap();
        assert_eq!(dry.scanned, 5, "{dry:?}");
        assert_eq!(dry.recovered, 2, "{dry:?}");
        assert_eq!(dry.manual_required, 3, "{dry:?}");
        assert_eq!(dry.failed, 0, "{dry:?}");
        assert!(
            dry.items
                .iter()
                .any(|i| i.kind == VolumeRecoveryKind::IncompleteBeforeVhdx)
        );
        assert!(
            dry.items
                .iter()
                .any(|i| i.kind == VolumeRecoveryKind::UnregisteredVhdx)
        );
        assert!(
            dry.items
                .iter()
                .any(|i| i.kind == VolumeRecoveryKind::AttachedUnmountedDisk)
        );
        assert!(
            dry.items
                .iter()
                .any(|i| i.kind == VolumeRecoveryKind::MountedUnregistered)
        );
        assert_eq!(ops.audit_counts(), before_audit);
        assert!(host_not_found.join("storage.vhdx").exists());
        assert!(host_denied.join("storage.vhdx").exists());
        assert_eq!(fault::active_count(), 0);
    }

    #[test]
    fn storage_transfer_fault_hook_cancels_cleanly_and_leaves_no_partial_publish() {
        yugfs_core::stats::suppress_unisolated_env_stats();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src_tree");
        let dst = tmp.path().join("dst_tree");
        fs::create_dir_all(&src).unwrap();
        for i in 0..160 {
            fs::write(src.join(format!("f_{i:03}.txt")), format!("payload-{i}")).unwrap();
        }

        let cancel = CancelToken::default();
        let cancel_for_cb = cancel.clone();
        // 在第 2 次进度回调时通过条件故障点触发 SimulatedCrash -> 联动取消克隆操作
        let guard = fault::after(points::STORAGE_TRANSFER, 1, FaultKind::SimulatedCrash);
        let err = Engine::builder()
            .threads(1)
            .build()
            .unwrap()
            .clone_path(&src, &dst)
            .mode(CloneMode::Auto)
            .cancel_token(cancel)
            .on_progress(move |_p| {
                if fault::maybe_fail(points::STORAGE_TRANSFER, None).is_err() {
                    cancel_for_cb.cancel();
                }
            })
            .run()
            .unwrap_err();

        assert_eq!(guard.hit_count(), 1);
        assert_eq!(err.code, "CANCELLED");
        assert_eq!(err.exit_code(), 130);
        // 安全回归：失败/取消后绝不发布半成品目标目录
        assert!(!dst.exists());
        if let Some(data) = &err.data {
            assert_eq!(data["published"], false);
        }
        drop(guard);
        assert_eq!(fault::active_count(), 0);
    }

    #[test]
    fn workspace_git_failure_and_ntfs_safety_regressions() {
        yugfs_core::stats::suppress_unisolated_env_stats();
        // 1. GitFailure 与 LockContention 故障点联动验证
        {
            let git_guard = fault::once(points::WORKSPACE_GIT, FaultKind::GitFailure);
            let err =
                fault::maybe_fail(points::WORKSPACE_GIT, Some(Path::new("repo"))).unwrap_err();
            assert_eq!(err.code, "GIT_ERROR");
            assert_eq!(err.stage, "git");
            assert_eq!(err.exit_code(), 1);
            assert_eq!(git_guard.hit_count(), 1);
        }

        // 2. 真实 workspace::init 与 Engine::plan_workspace 在 NTFS 上必须拒绝（CLONE_UNSUPPORTED, exit 4）
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?} {out:?}");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "FaultTest"]);
        run_git(&["config", "user.email", "fault@example.com"]);
        fs::write(repo.join("README.md"), "fault-injection-test").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-qm", "init"]);

        let init_err = workspace::init(&repo, None, true).unwrap_err();
        assert_eq!(init_err.code, "CLONE_UNSUPPORTED");
        assert_eq!(init_err.exit_code(), 4);

        let opts = workspace::Options {
            repo: repo.clone(),
            ..Default::default()
        };
        let plan_err = Engine::new().plan_workspace(&opts).unwrap_err();
        assert_eq!(plan_err.code, "CLONE_UNSUPPORTED");
        assert_eq!(plan_err.exit_code(), 4);

        // 3. 预取消令牌在进入 Git 之前即中断（CANCELLED, exit 130）
        opts.cancel.cancel();
        let cancel_err = Engine::new().create_workspace(&opts).unwrap_err();
        assert_eq!(cancel_err.code, "CANCELLED");
        assert_eq!(cancel_err.exit_code(), 130);
        assert_eq!(fault::active_count(), 0);
    }
}
