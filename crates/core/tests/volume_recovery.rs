//! Volume Manager 持久化操作日志、故障注入、幂等恢复与容量预检集成测试。
//!
//! 全部测试仅使用临时目录、真实 Windows 文件对象身份（FILE_ID_INFO）、真实 Windows 文件锁（LockFileEx）
//! 以及受控 Mock VolumeOps 后端，绝不创建真实大容量 VHDX，绝不触碰物理磁盘或现役受管卷。
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use yugfs_core::{
    Capabilities, Error, Result,
    volume::{
        AttachedDiskInfo, AutoMount, CapacityRisk, CapacitySnapshot, DiskPartitionInfo,
        DiskSession, HostVolumeInfo, PartitionCreated, VolumeOps, VolumeRecoverOptions,
        VolumeRecoveryKind, VolumeStage, create_with_ops, evaluate_capacity, info_in_with_ops,
        journals_dir, mount_in_with_ops, object_id_of, pending_journal_files, read_journal_in,
        recover_with_ops,
    },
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
    partition_style: u64, // 0=RAW, 2=GPT
    volume_guid: Option<String>,
    partition_offset: Option<u64>,
    partition_length: Option<u64>,
    file_system: Option<String>,
    can_clone: bool,
    free_bytes: Option<u64>,
}

#[derive(Default)]
struct MockInner {
    is_admin: bool,
    host_fs: String,
    host_free_bytes: Option<u64>,
    disks: HashMap<String, MockDiskState>, // vhdx_path_norm -> state
    mounts: HashMap<String, String>,       // mount_path_norm -> volume_guid
    mount_paths_by_guid: HashMap<String, Vec<String>>,
    extra_refs_volumes: Vec<(Capabilities, Vec<String>)>,
    crash_after: Option<VolumeStage>,
    fail_write_record: bool,
    next_disk_number: u32,
    next_guid_seq: u32,
    stage_barrier: Option<(VolumeStage, Arc<Barrier>, Arc<Barrier>)>,
    // 审计计数：用于断言 recover 期间绝不执行破坏性操作
    format_calls: usize,
    partition_calls: usize,
    initialize_calls: usize,
    mount_calls: usize,
}

#[derive(Clone)]
struct MockOps {
    inner: Arc<Mutex<MockInner>>,
}

impl MockOps {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MockInner {
                is_admin: true,
                host_fs: "NTFS".into(),
                host_free_bytes: Some(100 << 30),
                next_disk_number: 7,
                next_guid_seq: 1,
                ..Default::default()
            })),
        }
    }

    fn set_crash_after(&self, stage: Option<VolumeStage>) {
        self.inner.lock().unwrap().crash_after = stage;
    }

    fn set_fail_write_record(&self, fail: bool) {
        self.inner.lock().unwrap().fail_write_record = fail;
    }

    fn set_host_free_bytes(&self, bytes: Option<u64>) {
        self.inner.lock().unwrap().host_free_bytes = bytes;
    }

    fn set_stage_barrier(&self, stage: VolumeStage, enter: Arc<Barrier>, release: Arc<Barrier>) {
        self.inner.lock().unwrap().stage_barrier = Some((stage, enter, release));
    }

    fn mutate_disk(&self, vhdx_path: &Path, f: impl FnOnce(&mut MockDiskState)) {
        let mut g = self.inner.lock().unwrap();
        let disk = g
            .disks
            .get_mut(&norm_key(vhdx_path))
            .expect("mock disk should exist");
        f(disk);
    }

    fn add_extra_unregistered_mount(&self, guid: &str, mount_path: &Path) {
        let mut g = self.inner.lock().unwrap();
        let cap = Capabilities {
            volume: guid.to_string(),
            file_system: "ReFS".into(),
            cluster_bytes: 4096,
            block_refcounting: true,
            free_bytes: Some(48 << 30),
        };
        let mount_str = format!("{}\\", mount_path.display());
        g.mounts.insert(norm_key(mount_path), guid.to_string());
        g.extra_refs_volumes.push((cap, vec![mount_str]));
    }

    fn reset_destructive_counters(&self) {
        let mut g = self.inner.lock().unwrap();
        g.format_calls = 0;
        g.partition_calls = 0;
        g.initialize_calls = 0;
        g.mount_calls = 0;
    }

    fn destructive_counters(&self) -> (usize, usize, usize, usize) {
        let g = self.inner.lock().unwrap();
        (
            g.initialize_calls,
            g.partition_calls,
            g.format_calls,
            g.mount_calls,
        )
    }
}

struct MockDiskSession {
    ops: MockOps,
    vhdx_key: String,
}

impl DiskSession for MockDiskSession {
    fn identity(&self) -> Result<String> {
        let g = self.ops.inner.lock().unwrap();
        let d = g
            .disks
            .get(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "probe", "模拟镜像不存在"))?;
        Ok(d.virtual_disk_id.clone())
    }

    fn disk_number(&self) -> Result<u32> {
        let g = self.ops.inner.lock().unwrap();
        let d = g
            .disks
            .get(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "probe", "模拟镜像不存在"))?;
        if !d.attached {
            return Err(Error {
                os_code: Some(1168),
                ..Error::new("VOLUME_NOT_READY", "probe", "磁盘未附加")
            });
        }
        Ok(d.disk_number)
    }

    fn wait_disk_number(&self) -> Result<u32> {
        self.disk_number()
    }

    fn extent(&self, volume_guid: &str) -> Result<(u64, u64)> {
        let g = self.ops.inner.lock().unwrap();
        let d = g
            .disks
            .get(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "probe", "模拟镜像不存在"))?;
        if !d.attached {
            return Err(Error::new("PATH_UNSAFE", "verify", "磁盘未附加"));
        }
        match (&d.volume_guid, d.partition_offset, d.partition_length) {
            (Some(vg), Some(off), Some(len)) if vg.eq_ignore_ascii_case(volume_guid) => {
                Ok((off, len))
            }
            _ => Err(Error::new(
                "PATH_UNSAFE",
                "verify",
                "卷区段与虚拟磁盘不匹配",
            )),
        }
    }

    fn attach(&self) -> Result<()> {
        let mut g = self.ops.inner.lock().unwrap();
        let d = g
            .disks
            .get_mut(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "attach", "模拟镜像不存在"))?;
        d.attached = true;
        Ok(())
    }

    fn initialize_gpt(&self, disk_number: u32, size: u64, identity: &str) -> Result<()> {
        let mut g = self.ops.inner.lock().unwrap();
        g.initialize_calls += 1;
        let d = g
            .disks
            .get_mut(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "initialize", "模拟镜像不存在"))?;
        if !d.attached
            || d.disk_number != disk_number
            || d.bus_type != 15
            || d.size != size
            || d.virtual_disk_id != identity
            || d.partition_style != 0
        {
            return Err(Error::new(
                "PATH_UNSAFE",
                "initialize",
                "初始化前虚拟磁盘核验失败",
            ));
        }
        d.partition_style = 2;
        Ok(())
    }

    fn create_partition(
        &self,
        disk_number: u32,
        size: u64,
        identity: &str,
    ) -> Result<PartitionCreated> {
        let mut g = self.ops.inner.lock().unwrap();
        g.partition_calls += 1;
        let seq = g.next_guid_seq;
        g.next_guid_seq += 1;
        let guid = format!(r"\\?\Volume{{11111111-2222-3333-4444-{seq:012x}}}\");
        let d = g
            .disks
            .get_mut(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "partition", "模拟镜像不存在"))?;
        if !d.attached
            || d.disk_number != disk_number
            || d.bus_type != 15
            || d.size != size
            || d.virtual_disk_id != identity
            || d.partition_style != 2
        {
            return Err(Error::new(
                "PATH_UNSAFE",
                "partition",
                "分区前虚拟磁盘核验失败",
            ));
        }
        d.volume_guid = Some(guid.clone());
        d.partition_offset = Some(MOCK_OFFSET);
        d.partition_length = Some(MOCK_LENGTH);
        d.file_system = Some("RAW".into());
        Ok(PartitionCreated {
            volume_guid: guid,
            partition_offset: MOCK_OFFSET,
            partition_length: MOCK_LENGTH,
        })
    }

    fn format_refs(
        &self,
        disk_number: u32,
        size: u64,
        identity: &str,
        volume_guid: &str,
        expected_extent: (u64, u64),
    ) -> Result<()> {
        let mut g = self.ops.inner.lock().unwrap();
        g.format_calls += 1;
        let d = g
            .disks
            .get_mut(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "format", "模拟镜像不存在"))?;
        if !d.attached
            || d.disk_number != disk_number
            || d.bus_type != 15
            || d.size != size
            || d.virtual_disk_id != identity
            || d.partition_style != 2
            || d.volume_guid.as_deref() != Some(volume_guid)
            || (d.partition_offset, d.partition_length)
                != (Some(expected_extent.0), Some(expected_extent.1))
        {
            return Err(Error::new(
                "PATH_UNSAFE",
                "format",
                "格式化前虚拟磁盘或区段核验失败",
            ));
        }
        d.file_system = Some("ReFS".into());
        d.can_clone = true;
        d.free_bytes = Some(50 << 30);
        Ok(())
    }

    fn inspect_attached(&self) -> Result<Option<AttachedDiskInfo>> {
        let g = self.ops.inner.lock().unwrap();
        let d = g
            .disks
            .get(&self.vhdx_key)
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "probe", "模拟镜像不存在"))?;
        if !d.attached {
            return Ok(None);
        }
        let mut partitions = Vec::new();
        if let (Some(off), Some(len)) = (d.partition_offset, d.partition_length) {
            partitions.push(DiskPartitionInfo {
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
            partitions,
        }))
    }
}

impl VolumeOps for MockOps {
    fn check_admin(&self) -> Result<()> {
        if self.inner.lock().unwrap().is_admin {
            Ok(())
        } else {
            Err(Error::new("ACCESS_DENIED", "preflight", "请使用管理员令牌"))
        }
    }

    fn is_admin(&self) -> bool {
        self.inner.lock().unwrap().is_admin
    }

    fn host_capabilities(&self, _host_dir: &File) -> Result<HostVolumeInfo> {
        let g = self.inner.lock().unwrap();
        Ok(HostVolumeInfo {
            file_system: g.host_fs.clone(),
            free_bytes: g.host_free_bytes,
        })
    }

    fn image_info(&self, vhdx_path: &Path) -> Result<(yugfs_core::volume::ObjectId, u64, u64)> {
        let oid = object_id_of(vhdx_path)?;
        let len = fs::metadata(vhdx_path)?.len();
        Ok((oid, len, len))
    }

    fn create_vhdx(&self, vhdx_path: &Path, size: u64) -> Result<Box<dyn DiskSession>> {
        // 创建轻量级本地占位文件以获得真实的 Windows NTFS ObjectId（绝不分配 52 GiB）
        let mut f = File::create_new(vhdx_path)?;
        f.write_all(b"MOCK-VHDX-HEADER")?;
        f.sync_all()?;

        let mut g = self.inner.lock().unwrap();
        let disk_number = g.next_disk_number;
        g.next_disk_number += 1;
        let vdid = format!("{{aaaaaaaa-bbbb-cccc-dddd-{disk_number:012x}}}");
        let key = norm_key(vhdx_path);
        g.disks.insert(
            key.clone(),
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
        Ok(Box::new(MockDiskSession {
            ops: self.clone(),
            vhdx_key: key,
        }))
    }

    fn open_disk(&self, vhdx_path: &Path, _write: bool) -> Result<Box<dyn DiskSession>> {
        let key = norm_key(vhdx_path);
        let g = self.inner.lock().unwrap();
        if !g.is_admin {
            return Err(Error {
                os_code: Some(5),
                ..Error::new("ACCESS_DENIED", "openImage", "拒绝访问")
            });
        }
        if !g.disks.contains_key(&key) {
            return Err(Error::new(
                "SOURCE_NOT_FOUND",
                "openImage",
                "未找到模拟镜像",
            ));
        }
        Ok(Box::new(MockDiskSession {
            ops: self.clone(),
            vhdx_key: key,
        }))
    }

    fn is_mount_point(&self, mount_path: &Path, _entry_file: &File) -> Result<bool> {
        let g = self.inner.lock().unwrap();
        Ok(g.mounts.contains_key(&norm_key(mount_path)))
    }

    fn mount_volume(&self, mount_path: &Path, volume_guid: &str) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        g.mount_calls += 1;
        g.mounts
            .insert(norm_key(mount_path), volume_guid.to_string());
        g.mount_paths_by_guid
            .entry(volume_guid.to_ascii_lowercase())
            .or_default()
            .push(format!("{}\\", mount_path.display()));
        Ok(())
    }

    fn mount_point_guid(&self, mount_path: &Path) -> Result<String> {
        let g = self.inner.lock().unwrap();
        g.mounts
            .get(&norm_key(mount_path))
            .cloned()
            .ok_or_else(|| Error::new("SOURCE_NOT_FOUND", "probe", "路径未挂载"))
    }

    fn describe_volume(&self, volume_guid: &str) -> Result<Capabilities> {
        let g = self.inner.lock().unwrap();
        for d in g.disks.values() {
            if d.volume_guid
                .as_deref()
                .is_some_and(|vg| vg.eq_ignore_ascii_case(volume_guid))
            {
                if !d.attached {
                    return Err(Error {
                        os_code: Some(2),
                        ..Error::new("SOURCE_NOT_FOUND", "probe", "系统找不到指定的文件。")
                    });
                }
                return Ok(Capabilities {
                    volume: volume_guid.to_string(),
                    file_system: d.file_system.clone().unwrap_or_else(|| "RAW".into()),
                    cluster_bytes: 4096,
                    block_refcounting: d.can_clone,
                    free_bytes: d.free_bytes,
                });
            }
        }
        for (cap, _) in &g.extra_refs_volumes {
            if cap.volume.eq_ignore_ascii_case(volume_guid) {
                return Ok(cap.clone());
            }
        }
        Err(Error::new("SOURCE_NOT_FOUND", "probe", "未知卷 GUID"))
    }

    fn volume_mounts(&self, volume_guid: &str) -> Result<Vec<String>> {
        let g = self.inner.lock().unwrap();
        if let Some(paths) = g.mount_paths_by_guid.get(&volume_guid.to_ascii_lowercase()) {
            return Ok(paths.clone());
        }
        for (cap, mounts) in &g.extra_refs_volumes {
            if cap.volume.eq_ignore_ascii_case(volume_guid) {
                return Ok(mounts.clone());
            }
        }
        Ok(Vec::new())
    }

    fn list_refs_volumes(&self) -> Result<Vec<Capabilities>> {
        let g = self.inner.lock().unwrap();
        let mut out = Vec::new();
        for d in g.disks.values() {
            if d.file_system.as_deref() == Some("ReFS")
                && let Some(vg) = &d.volume_guid
            {
                out.push(Capabilities {
                    volume: vg.clone(),
                    file_system: "ReFS".into(),
                    cluster_bytes: 4096,
                    block_refcounting: d.can_clone,
                    free_bytes: d.free_bytes,
                });
            }
        }
        for (cap, _) in &g.extra_refs_volumes {
            out.push(cap.clone());
        }
        Ok(out)
    }

    fn register_auto_mount(&self, _volume_id: &str, _root: &Path, _reg_path: &Path) -> Result<()> {
        Ok(())
    }

    fn auto_mount_status(&self, _volume_id: &str) -> Option<AutoMount> {
        None
    }

    fn before_write_record(&self, _reg_path: &Path, _volume_id: &str) -> Result<()> {
        if self.inner.lock().unwrap().fail_write_record {
            Err(Error::new(
                "IO_ERROR",
                "register",
                "注入故障：模拟正式登记记录写入失败",
            ))
        } else {
            Ok(())
        }
    }

    fn after_stage(&self, stage: VolumeStage) -> Result<()> {
        let barrier_pair = {
            let mut g = self.inner.lock().unwrap();
            if g.stage_barrier
                .as_ref()
                .is_some_and(|(s, _, _)| *s == stage)
            {
                g.stage_barrier.take().map(|(_, e, r)| (e, r))
            } else {
                None
            }
        };
        if let Some((enter, release)) = barrier_pair {
            enter.wait();
            release.wait();
        }
        if self.inner.lock().unwrap().crash_after == Some(stage) {
            return Err(Error::new(
                "INJECTED_CRASH",
                stage.as_str(),
                format!("注入硬崩溃：在 {stage} 落盘后中断"),
            ));
        }
        Ok(())
    }
}

fn only_journal_id(reg: &Path) -> String {
    let files = pending_journal_files(reg).unwrap();
    assert_eq!(files.len(), 1, "expected 1 journal, got {files:?}");
    files[0].file_stem().unwrap().to_string_lossy().to_string()
}

fn formal_record_files(reg: &Path) -> Vec<PathBuf> {
    if !reg.exists() {
        return vec![];
    }
    fs::read_dir(reg)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|s| s == "json"))
        .collect()
}

// ============================================================================
// 场景 1-5：Created / Attached / Initialized / Partitioned / Formatted 中断
// ============================================================================
#[test]
fn scenario_1_to_5_interruptions_before_mount_preserve_artifacts_and_report_manual() {
    let cases = [
        (
            VolumeStage::Created,
            VolumeRecoveryKind::UnregisteredVhdx,
            "未附加 VHDX",
        ),
        (
            VolumeStage::Attached,
            VolumeRecoveryKind::AttachedUnmountedDisk,
            "RAW",
        ),
        (
            VolumeStage::Initialized,
            VolumeRecoveryKind::AttachedUnmountedDisk,
            "GPT",
        ),
        (
            VolumeStage::Partitioned,
            VolumeRecoveryKind::AttachedUnmountedDisk,
            "RAW",
        ),
        (
            VolumeStage::Formatted,
            VolumeRecoveryKind::AttachedUnmountedDisk,
            "ReFS",
        ),
    ];

    for (crash_stage, expected_kind, expected_hint_substr) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        let host = tmp.path().join("vol-host");
        let ops = MockOps::new();
        ops.set_crash_after(Some(crash_stage));

        let err = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
        assert_eq!(err.code, "INJECTED_CRASH");

        // 核验 journal 字段按阶段真实填充，绝不提前伪造
        let op_id = only_journal_id(&reg);
        let j = read_journal_in(&reg, &op_id).unwrap();
        assert_eq!(j.stage, crash_stage);
        assert!(j.host_id.is_some());
        assert!(j.entry_id.is_some());
        assert!(j.image_id.is_some());
        assert_eq!(
            j.virtual_disk_id.is_some(),
            crash_stage != VolumeStage::Created
        );
        assert_eq!(
            j.volume_guid.is_some(),
            matches!(
                crash_stage,
                VolumeStage::Partitioned | VolumeStage::Formatted
            )
        );
        assert!(formal_record_files(&reg).is_empty());

        ops.reset_destructive_counters();
        let rep = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(reg.clone()),
                dry_run: false,
                volume_id: None,
            },
            &ops,
        )
        .unwrap();

        assert_eq!(rep.scanned, 1, "stage={crash_stage:?} rep={rep:?}");
        assert_eq!(rep.recovered, 0);
        assert_eq!(rep.manual_required, 1);
        assert_eq!(rep.failed, 0);
        assert_eq!(rep.items[0].kind, expected_kind);
        assert_eq!(rep.items[0].action, "manual_required");
        assert_eq!(rep.items[0].stage, Some(crash_stage));
        assert!(
            rep.items[0].reason.contains(expected_hint_substr),
            "stage={crash_stage:?}, reason={}",
            rep.items[0].reason
        );

        // 安全铁律：recover 绝不删除 VHDX、绝不重新初始化/分区/格式化/强制挂载
        assert!(host.join("storage.vhdx").exists());
        assert_eq!(pending_journal_files(&reg).unwrap().len(), 1);
        assert_eq!(ops.destructive_counters(), (0, 0, 0, 0));
    }
}

// ============================================================================
// 场景 6：挂载后中断（Mounted）
// ============================================================================
#[test]
fn scenario_6_interrupted_after_mount_verifies_live_and_registers_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();
    ops.set_crash_after(Some(VolumeStage::Mounted));

    let err = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    assert_eq!(err.code, "INJECTED_CRASH");
    let op_id = only_journal_id(&reg);
    assert_eq!(
        read_journal_in(&reg, &op_id).unwrap().stage,
        VolumeStage::Mounted
    );
    assert!(formal_record_files(&reg).is_empty());

    // dry-run 不写入正式登记、不删除 journal
    let dry = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: true,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(dry.recovered, 1);
    assert_eq!(dry.items[0].action, "would_recover");
    assert!(formal_record_files(&reg).is_empty());
    assert_eq!(pending_journal_files(&reg).unwrap().len(), 1);

    // 真实恢复：实时核验全部 8 项身份与 ReFS 块克隆通过后补写正式登记并清理日志
    let run = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(run.recovered, 1);
    assert_eq!(run.manual_required, 0);
    assert_eq!(run.items[0].kind, VolumeRecoveryKind::MountedUnregistered);
    assert_eq!(run.items[0].action, "recovered");
    assert!(run.items[0].record_written);
    assert!(run.items[0].journal_removed);
    assert_eq!(formal_record_files(&reg).len(), 1);
    assert!(pending_journal_files(&reg).unwrap().is_empty());
}

// ============================================================================
// 场景 7 & 13：写入正式登记记录前中断（Validating）+ 重复执行 recover 严格幂等
// ============================================================================
#[test]
fn scenario_7_and_13_validating_crash_recovers_and_is_strictly_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();
    ops.set_crash_after(Some(VolumeStage::Validating));

    let err = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    assert_eq!(err.code, "INJECTED_CRASH");
    let op_id = only_journal_id(&reg);
    let j = read_journal_in(&reg, &op_id).unwrap();
    assert_eq!(j.stage, VolumeStage::Validating);
    assert!(j.passed_validation());
    assert!(formal_record_files(&reg).is_empty());

    // 第一次 recover：补写正式登记记录并清理 journal
    let first = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(first.scanned, 1);
    assert_eq!(first.recovered, 1);
    assert_eq!(first.manual_required, 0);
    assert!(first.items[0].record_written);
    assert!(first.items[0].journal_removed);

    let rec_path = reg.join(format!("{op_id}.json"));
    let rec_bytes_before = fs::read(&rec_path).unwrap();
    let rec_json: serde_json::Value = serde_json::from_slice(&rec_bytes_before).unwrap();
    assert_eq!(rec_json["partitionOffset"], MOCK_OFFSET);
    assert_eq!(rec_json["partitionLength"], MOCK_LENGTH);

    // 第二次 recover（场景 13）：严格幂等，无任何多余副作用
    ops.reset_destructive_counters();
    let second = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(second.scanned, 1);
    assert_eq!(second.recovered, 0);
    assert_eq!(second.manual_required, 0);
    assert_eq!(second.skipped, 1);
    assert_eq!(second.failed, 0);
    assert_eq!(second.items[0].kind, VolumeRecoveryKind::Healthy);
    assert_eq!(second.items[0].action, "skipped");
    assert_eq!(fs::read(&rec_path).unwrap(), rec_bytes_before);
    assert_eq!(ops.destructive_counters(), (0, 0, 0, 0));
}

// ============================================================================
// 场景 8：正式登记记录写入失败（RecoveryRequired）-> 解除故障后 recover 幂等补齐
// ============================================================================
#[test]
fn scenario_8_record_write_failure_marks_recovery_required_and_recovers_after_fix() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();
    ops.set_fail_write_record(true);

    let err = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    assert_eq!(err.stage, "register");
    assert_eq!(err.code, "IO_ERROR");
    assert!(formal_record_files(&reg).is_empty());

    let op_id = only_journal_id(&reg);
    let j = read_journal_in(&reg, &op_id).unwrap();
    assert_eq!(j.stage, VolumeStage::RecoveryRequired);
    assert!(j.last_error.is_some());
    assert!(j.recovery_hint.is_some());

    // 故障未解除时执行 recover：报 failed 且完整保留 journal
    let still_failing = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(still_failing.failed, 1);
    assert_eq!(still_failing.recovered, 0);
    assert_eq!(pending_journal_files(&reg).unwrap().len(), 1);

    // 解除写入故障后再次 recover：安全补齐正式登记记录并清理 journal
    ops.set_fail_write_record(false);
    let recovered = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(recovered.recovered, 1);
    assert_eq!(recovered.failed, 0);
    assert!(recovered.items[0].record_written);
    assert!(recovered.items[0].journal_removed);
    assert!(reg.join(format!("{op_id}.json")).exists());
    assert!(pending_journal_files(&reg).unwrap().is_empty());
}

// ============================================================================
// 场景 9：多线程并发在同一宿主目录创建（真实 LockFileEx 建卷互斥锁防冲突 + recover 跳过 InProgress）
// ============================================================================
#[test]
fn scenario_9_concurrent_create_on_same_host_is_blocked_by_lock_and_recover_skips_in_progress() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("shared-host");
    let ops = MockOps::new();

    let enter = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    ops.set_stage_barrier(VolumeStage::Creating, enter.clone(), release.clone());

    let reg1 = reg.clone();
    let host1 = host.clone();
    let ops1 = ops.clone();
    let t1 =
        std::thread::spawn(move || create_with_ops(&host1, VOLUME_SIZE, false, Some(&reg1), &ops1));

    // 等待线程 1 持有宿主互斥锁并持久化 Creating 日志
    enter.wait();

    // 并发线程 2 在同一宿主目录（即使大小写不同）建卷，必须立刻被互斥锁拦截
    let host_upper = PathBuf::from(host.to_string_lossy().to_uppercase());
    let conflict = create_with_ops(&host_upper, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    assert_eq!(conflict.code, "TARGET_BUSY");
    assert_eq!(conflict.stage, "lock");

    // 此时运行 recover 必须识别为 InProgress 并跳过，不干扰正在进行的建卷
    let during = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(during.scanned, 1);
    assert_eq!(during.skipped, 1);
    assert_eq!(during.recovered, 0);
    assert_eq!(during.items[0].kind, VolumeRecoveryKind::InProgress);
    assert_eq!(during.items[0].action, "skipped");

    // 放行线程 1 完成建卷
    release.wait();
    let vol = t1.join().unwrap().unwrap();
    assert!(vol.mounted);
    assert!(pending_journal_files(&reg).unwrap().is_empty());
    assert!(reg.join(format!("{}.json", vol.volume_id)).exists());
}

// ============================================================================
// 场景 10：宿主空间不足（预检拦截 + ReFS 150 GiB 可用但宿主 NTFS 不足精准预警/阻断）
// ============================================================================
#[test]
fn scenario_10_host_space_preflight_blocks_create_and_detects_refs_vs_host_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("low-host");
    let ops = MockOps::new();
    ops.set_host_free_bytes(Some(512 << 20)); // 512 MiB < 1 GiB 硬阻断阈值

    let err = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    assert_eq!(err.code, "DISK_FULL");
    assert_eq!(err.stage, "preflight");
    assert!(!host.join("storage.vhdx").exists());
    assert!(pending_journal_files(&reg).unwrap().is_empty());

    // ReFS 卷内还有 150 GiB，但宿主 NTFS 仅剩 800 MiB -> 硬阻断
    let cap_blocked = evaluate_capacity(
        &CapacitySnapshot {
            volume_id: Some("vol-cap".into()),
            managed: true,
            volume_free_bytes: Some(150 << 30),
            host_free_bytes: Some(800 << 20),
            virtual_bytes: Some(200 << 30),
            image_length: Some(200 << 30),
            host_allocated_bytes: Some(50 << 30),
            ..Default::default()
        },
        0,
    );
    assert!(cap_blocked.blocked);
    assert_eq!(cap_blocked.risk, CapacityRisk::Blocked);
    assert!(
        cap_blocked
            .issues
            .iter()
            .any(|i| i.code == "HOST_SPACE_INSUFFICIENT")
    );

    // ReFS 卷内还有 150 GiB，宿主 NTFS 剩余 3 GiB，但上层 workspace/baseline 需写入 4 GiB -> 硬阻断
    let cap_write_blocked = evaluate_capacity(
        &CapacitySnapshot {
            volume_id: Some("vol-cap".into()),
            managed: true,
            volume_free_bytes: Some(150 << 30),
            host_free_bytes: Some(3 << 30),
            virtual_bytes: Some(200 << 30),
            ..Default::default()
        },
        4 << 30,
    );
    assert!(cap_write_blocked.blocked);
    assert_eq!(cap_write_blocked.risk, CapacityRisk::Blocked);
}

// ============================================================================
// 场景 11：磁盘身份变化（VirtualDiskId 变化 -> recover 拒绝自动恢复并报警）
// ============================================================================
#[test]
fn scenario_11_virtual_disk_id_change_is_rejected_for_both_journal_and_formal_record() {
    // 子场景 A：未登记 journal 在 Validating 阶段后发生 VirtualDiskId 变化
    {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        let host = tmp.path().join("vol-host");
        let ops = MockOps::new();
        ops.set_crash_after(Some(VolumeStage::Validating));

        let _ = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
        ops.mutate_disk(&host.join("storage.vhdx"), |d| {
            d.virtual_disk_id = "{99999999-9999-9999-9999-999999999999}".into();
        });

        let rep = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(reg.clone()),
                dry_run: false,
                volume_id: None,
            },
            &ops,
        )
        .unwrap();
        assert_eq!(rep.recovered, 0);
        assert_eq!(rep.manual_required, 1);
        assert_eq!(rep.items[0].kind, VolumeRecoveryKind::IdentityMismatch);
        assert!(rep.items[0].reason.contains("VirtualDiskId"));
        assert!(formal_record_files(&reg).is_empty());
        assert_eq!(pending_journal_files(&reg).unwrap().len(), 1);
    }

    // 子场景 B：已登记正式记录发生 VirtualDiskId 变化 -> 拒绝覆盖或卸载
    {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        let host = tmp.path().join("vol-host");
        let ops = MockOps::new();
        let vol = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap();
        let rec_path = reg.join(format!("{}.json", vol.volume_id));
        let orig_bytes = fs::read(&rec_path).unwrap();

        ops.mutate_disk(&host.join("storage.vhdx"), |d| {
            d.virtual_disk_id = "{88888888-8888-8888-8888-888888888888}".into();
        });

        let rep = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(reg.clone()),
                dry_run: false,
                volume_id: None,
            },
            &ops,
        )
        .unwrap();
        assert_eq!(rep.manual_required, 1);
        assert_eq!(rep.recovered, 0);
        assert_eq!(rep.items[0].kind, VolumeRecoveryKind::IdentityMismatch);
        assert_eq!(fs::read(&rec_path).unwrap(), orig_bytes);
    }
}

// ============================================================================
// 场景 12：挂载入口被替换（真实目录被重建/替换 -> 真实 Windows ObjectId 变化 -> recover 拒绝并保留现场）
// ============================================================================
#[test]
fn scenario_12_replaced_mount_entry_is_detected_by_real_object_id_and_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();
    ops.set_crash_after(Some(VolumeStage::Validating));

    let _ = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    let mount_path = host.join("yugfs.volume");
    let backup = host.join("yugfs.volume.old");
    fs::rename(&mount_path, &backup).unwrap();
    fs::create_dir(&mount_path).unwrap();
    // 确认真实 Windows ObjectId 已改变
    assert_ne!(
        object_id_of(&mount_path).unwrap(),
        object_id_of(&backup).unwrap()
    );

    let rep = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(rep.recovered, 0);
    assert_eq!(rep.manual_required, 1);
    assert_eq!(rep.items[0].kind, VolumeRecoveryKind::IdentityMismatch);
    assert!(rep.items[0].reason.contains("entry_id"));
    assert!(formal_record_files(&reg).is_empty());
    assert!(host.join("storage.vhdx").exists());
    assert!(mount_path.exists());
    assert!(backup.exists());
}

// ============================================================================
// 场景 14：已存在用户数据的未登记卷（禁止自动删除/格式化/分区/卸载，输出人工核查建议）
// ============================================================================
#[test]
fn scenario_14_unregistered_volume_with_user_data_never_modified_or_deleted() {
    // 子场景 A：Mounted 阶段中断（未通过 Validating），且挂载点内已有真实用户文件
    {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        let host = tmp.path().join("vol-host");
        let ops = MockOps::new();
        ops.set_crash_after(Some(VolumeStage::Mounted));

        let _ = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
        let user_file = host.join("yugfs.volume").join("important-work.txt");
        fs::write(&user_file, b"precious user data").unwrap();

        ops.reset_destructive_counters();
        let rep = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(reg.clone()),
                dry_run: false,
                volume_id: None,
            },
            &ops,
        )
        .unwrap();
        assert_eq!(rep.recovered, 0);
        assert_eq!(rep.manual_required, 1);
        assert_eq!(
            rep.items[0].kind,
            VolumeRecoveryKind::UnregisteredWithUserData
        );
        assert_eq!(rep.items[0].action, "manual_required");
        assert!(formal_record_files(&reg).is_empty());
        assert_eq!(fs::read(&user_file).unwrap(), b"precious user data");
        assert!(host.join("storage.vhdx").exists());
        assert_eq!(ops.destructive_counters(), (0, 0, 0, 0));
    }

    // 子场景 B：完全无 journal 且无正式登记的已挂载受管布局卷，包含用户数据
    {
        let tmp = tempfile::tempdir().unwrap();
        let reg = tmp.path().join("reg");
        fs::create_dir_all(&reg).unwrap();
        let orphan_host = tmp.path().join("orphan-host");
        let orphan_mount = orphan_host.join("yugfs.volume");
        fs::create_dir_all(&orphan_mount).unwrap();
        let orphan_vhdx = orphan_host.join("storage.vhdx");
        fs::write(&orphan_vhdx, b"ORPHAN-VHDX").unwrap();
        let user_file = orphan_mount.join("repo-notes.md");
        fs::write(&user_file, b"do not delete").unwrap();

        let ops = MockOps::new();
        ops.add_extra_unregistered_mount(
            r"\\?\Volume{55555555-6666-7777-8888-999999999999}\",
            &orphan_mount,
        );
        ops.reset_destructive_counters();

        let rep = recover_with_ops(
            &VolumeRecoverOptions {
                home: Some(reg.clone()),
                dry_run: false,
                volume_id: None,
            },
            &ops,
        )
        .unwrap();
        assert_eq!(rep.scanned, 1);
        assert_eq!(rep.recovered, 0);
        assert_eq!(rep.manual_required, 1);
        assert_eq!(
            rep.items[0].kind,
            VolumeRecoveryKind::UnregisteredWithUserData
        );
        assert_eq!(fs::read(&user_file).unwrap(), b"do not delete");
        assert_eq!(fs::read(&orphan_vhdx).unwrap(), b"ORPHAN-VHDX");
        assert_eq!(ops.destructive_counters(), (0, 0, 0, 0));
    }
}

// ============================================================================
// 额外必测：损坏正式登记记录、损坏操作日志、写日志与磁盘操作中断窗口、非虚拟总线拦截
// ============================================================================
#[test]
fn corrupted_record_and_journal_are_reported_safely_without_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let jdir = journals_dir(&reg);
    fs::create_dir_all(&jdir).unwrap();

    let bad_record = reg.join("deadbeef-0001.json");
    let bad_journal = jdir.join("deadbeef-0002.json");
    fs::write(&bad_record, "{ truncated json").unwrap();
    fs::write(&bad_journal, "{ \"version\": 999, \"bad\": true }").unwrap();

    let ops = MockOps::new();
    let rep = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();

    assert_eq!(rep.scanned, 2);
    assert_eq!(rep.manual_required, 2);
    assert_eq!(rep.recovered, 0);
    assert_eq!(rep.errors.len(), 2);
    let kinds: HashSet<_> = rep.items.iter().map(|i| i.kind).collect();
    assert!(kinds.contains(&VolumeRecoveryKind::CorruptedRecord));
    assert!(kinds.contains(&VolumeRecoveryKind::CorruptedJournal));
    // 严禁自动删除损坏的登记记录或操作日志
    assert!(bad_record.exists());
    assert!(bad_journal.exists());
}

#[test]
fn crash_window_between_vhdx_create_and_journal_update_probes_real_disk() {
    // 模拟：journal 仍停留在 Creating，但 storage.vhdx 在崩溃窗口前已真实创建在磁盘上
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();
    ops.set_crash_after(Some(VolumeStage::Creating));

    let _ = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    let op_id = only_journal_id(&reg);
    assert_eq!(
        read_journal_in(&reg, &op_id).unwrap().stage,
        VolumeStage::Creating
    );

    // 模拟 VHDX 已落盘但 journal 尚未推进到 Created
    let vhdx = host.join("storage.vhdx");
    let _ = ops.create_vhdx(&vhdx, VOLUME_SIZE).unwrap();

    // recover 不得盲信 journal 的 Creating 而删日志，必须实时发现 storage.vhdx 存在并报人工处理
    let rep = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(rep.manual_required, 1);
    assert_eq!(rep.recovered, 0);
    assert_eq!(rep.items[0].kind, VolumeRecoveryKind::UnregisteredVhdx);
    assert!(vhdx.exists());
    assert_eq!(pending_journal_files(&reg).unwrap().len(), 1);
}

#[test]
fn non_virtual_bus_type_is_rejected_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();
    ops.set_crash_after(Some(VolumeStage::Validating));

    let _ = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap_err();
    // 模拟总线类型异常（17 = NVMe，非 15 Virtual）
    ops.mutate_disk(&host.join("storage.vhdx"), |d| {
        d.bus_type = 17;
    });

    let rep = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: false,
            volume_id: None,
        },
        &ops,
    )
    .unwrap();
    assert_eq!(rep.recovered, 0);
    assert_eq!(rep.manual_required, 1);
    assert_eq!(rep.items[0].kind, VolumeRecoveryKind::IdentityMismatch);
    assert!(rep.items[0].reason.contains("总线类型"));
    assert!(formal_record_files(&reg).is_empty());
}

#[test]
fn concurrent_create_stress_only_one_thread_wins_host_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("race-host");
    let ops = MockOps::new();
    let barrier = Arc::new(Barrier::new(4));
    let winners = Arc::new(AtomicUsize::new(0));
    let busy_or_exists = Arc::new(AtomicUsize::new(0));
    let unexpected = Arc::new(AtomicBool::new(false));

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let reg = reg.clone();
            let host = host.clone();
            let ops = ops.clone();
            let b = barrier.clone();
            let w = winners.clone();
            let be = busy_or_exists.clone();
            let unexp = unexpected.clone();
            std::thread::spawn(move || {
                b.wait();
                match create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops) {
                    Ok(_) => {
                        w.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) if matches!(e.code, "TARGET_BUSY" | "TARGET_EXISTS") => {
                        be.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(_) => {
                        unexp.store(true, Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }
    assert!(!unexpected.load(Ordering::SeqCst));
    assert_eq!(winners.load(Ordering::SeqCst), 1);
    assert_eq!(busy_or_exists.load(Ordering::SeqCst), 3);
    assert_eq!(formal_record_files(&reg).len(), 1);
    assert!(pending_journal_files(&reg).unwrap().is_empty());
}

#[test]
fn reboot_dangling_mount_point_remounts_and_reports_unmounted_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();

    let created = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap();
    assert!(created.mounted);
    ops.reset_destructive_counters();

    // 模拟 Windows 重启：VHDX 自动分离（attached = false），但 NTFS 上的 yugfs.volume 挂载点仍持久化保留
    ops.mutate_disk(&host.join("storage.vhdx"), |d| {
        d.attached = false;
    });

    // 1. 管理员权限下 info 应干净报告 mounted=false，而不是因悬空挂载点报 SOURCE_NOT_FOUND
    let detached_info = info_in_with_ops(&created.volume_id, &reg, &ops).unwrap();
    assert!(!detached_info.mounted);
    assert!(detached_info.mounts.is_empty());
    assert!(detached_info.capabilities.is_none());

    // 2. 普通用户权限下（无法打开 VHD 句柄）info 同样应干净报告 mounted=false
    ops.inner.lock().unwrap().is_admin = false;
    let non_admin_info = info_in_with_ops(&created.volume_id, &reg, &ops).unwrap();
    assert!(!non_admin_info.mounted);
    let non_admin_rec = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: true,
            volume_id: Some(created.volume_id.clone()),
        },
        &ops,
    )
    .unwrap();
    assert_eq!(non_admin_rec.manual_required, 0);
    assert_eq!(non_admin_rec.failed, 0);
    ops.inner.lock().unwrap().is_admin = true;

    // 3. recover 应将其识别为正常的重启脱挂状态，而非 IdentityMismatch
    let rec_rep = recover_with_ops(
        &VolumeRecoverOptions {
            home: Some(reg.clone()),
            dry_run: true,
            volume_id: Some(created.volume_id.clone()),
        },
        &ops,
    )
    .unwrap();
    assert_eq!(rec_rep.manual_required, 0);
    assert_eq!(rec_rep.failed, 0);

    // 4. mount 应自动重新附加 VHDX 并复用原有挂载点（不重复调用 mount_volume）
    let remounted = mount_in_with_ops(&created.volume_id, &reg, &ops).unwrap();
    assert!(remounted.mounted);
    assert_eq!(remounted.volume_guid, created.volume_guid);
    assert_eq!(ops.destructive_counters(), (0, 0, 0, 0));

    // 5. 已挂载后再次 mount 保持幂等
    let idempotent = mount_in_with_ops(&created.volume_id, &reg, &ops).unwrap();
    assert!(idempotent.mounted);
    assert_eq!(ops.destructive_counters(), (0, 0, 0, 0));
}

#[test]
fn dangling_mount_point_pointing_to_other_volume_is_rejected_without_attach() {
    let tmp = tempfile::tempdir().unwrap();
    let reg = tmp.path().join("reg");
    let host = tmp.path().join("vol-host");
    let ops = MockOps::new();

    let created = create_with_ops(&host, VOLUME_SIZE, false, Some(&reg), &ops).unwrap();
    let vhdx = host.join("storage.vhdx");
    let mount_path = host.join("yugfs.volume");

    // 模拟 VHDX 离线，同时挂载点被篡改为指向其他卷 GUID
    ops.mutate_disk(&vhdx, |d| {
        d.attached = false;
    });
    ops.inner.lock().unwrap().mounts.insert(
        norm_key(&mount_path),
        r"\\?\Volume{99999999-8888-7777-6666-555555555555}\".into(),
    );

    let mount_err = mount_in_with_ops(&created.volume_id, &reg, &ops).unwrap_err();
    assert_eq!(mount_err.code, "PATH_UNSAFE");
    // 绝不能在挂载点指向其他卷时触发 attach
    assert!(
        !ops.inner
            .lock()
            .unwrap()
            .disks
            .get(&norm_key(&vhdx))
            .unwrap()
            .attached
    );

    let info_err = info_in_with_ops(&created.volume_id, &reg, &ops).unwrap_err();
    assert_eq!(info_err.code, "PATH_UNSAFE");
}
