//! 只管理本工具新建并登记的动态 VHDX。挂载路径、镜像身份、虚拟磁盘 ID 与区段每次重新验证。
mod automount;
pub mod capacity;
pub mod compact;
pub mod journal;
mod native;
pub mod ops;
mod provider;
pub mod recovery;

use crate::{storage::platform::*, *};
pub use automount::{
    AutoMount, auto_mount_status, disable_auto_mount, enable_auto_mount, enable_auto_mount_with_exe,
};
pub use capacity::{
    BLOAT_MIN_ALLOC_BYTES, BLOAT_MIN_DELTA_BYTES, CapacityIssue, CapacityReport, CapacityRisk,
    CapacitySnapshot, HOST_FREE_BLOCK_BYTES, HOST_FREE_WARN_BYTES, VOLUME_FREE_BLOCK_BYTES,
    VOLUME_FREE_WARN_BYTES, check_volume_capacity, check_volume_capacity_in,
    enforce_volume_capacity, enforce_volume_capacity_in, evaluate_capacity,
    evaluate_host_for_create, evaluate_managed_volume_capacity, resolve_canonical_volume_id,
};
pub use compact::{CompactPreflightReport, preflight_compact};
pub use journal::{
    HostCreateLock, JOURNAL_VERSION, JournalError, ObjectId, VolumeJournal, VolumeStage,
    journals_dir, locks_dir, object_id_of, pending_journal_files, read_journal_in,
};
use native::*;
pub use ops::{
    AttachedDiskInfo, DiskPartitionInfo, DiskSession, HostVolumeInfo, PartitionCreated,
    RealVolumeOps, VolumeOps,
};
pub use recovery::{
    VolumeRecoverItem, VolumeRecoverOptions, VolumeRecoverReport, VolumeRecoveryKind, recover,
    recover_with_ops,
};

use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const ENTRY: &str = crate::MOUNT_NAME;

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) volume_id: String,
    pub(crate) root: PathBuf,
    pub(crate) host_id: Id,
    pub(crate) image_id: Id,
    pub(crate) entry_id: Id,
    pub(crate) virtual_disk_id: String,
    pub(crate) volume_guid: String,
    pub(crate) virtual_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) partition_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) partition_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) sparse: Option<bool>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Volume {
    pub volume_id: String,
    pub managed: bool,
    pub mounted: bool,
    pub mounts: Vec<String>,
    pub capabilities: Option<Capabilities>,
    pub image: Option<PathBuf>,
    pub virtual_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_used_bytes: Option<u64>,
    pub image_length: Option<u64>,
    pub host_allocated_bytes: Option<u64>,
    pub host_free_bytes: Option<u64>,
    pub virtual_disk_id: Option<String>,
    pub volume_guid: String,
    pub auto_mount: Option<AutoMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sparse: Option<bool>,
    #[serde(default)]
    pub is_physical_dev_drive: bool,
}

pub fn is_admin() -> bool {
    native::admin().is_ok()
}

#[derive(Debug, Serialize)]
pub struct Inventory {
    pub volumes: Vec<Volume>,
    pub errors: Vec<Error>,
}

pub(crate) fn wait<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    loop {
        match f() {
            Err(e)
                if start.elapsed() < Duration::from_secs(15)
                    && (e.code == "VOLUME_NOT_READY"
                        || matches!(e.os_code, Some(2 | 3 | 21 | 55 | 1167 | 1168 | 1005))) =>
            {
                std::thread::sleep(Duration::from_millis(150))
            }
            r => return r,
        }
    }
}

pub(crate) fn registry() -> Result<PathBuf> {
    let p = if let Some(v) = std::env::var_os("YUGFS_HOME") {
        PathBuf::from(v)
    } else {
        PathBuf::from(
            std::env::var_os("LOCALAPPDATA").ok_or_else(|| unsafe_path("未找到卷登记目录"))?,
        )
        .join("YuG-Agents-FS")
    };
    local(&p)
}

pub(crate) fn record_name(id: &str) -> Result<String> {
    if id.is_empty() || !id.bytes().all(|v| v.is_ascii_hexdigit() || v == b'-') {
        return Err(unsafe_path("卷 ID 无效"));
    }
    Ok(format!("{id}.json"))
}

pub(crate) fn read_record(id: &str) -> Result<Record> {
    read_record_in(id, &registry()?)
}

pub(crate) fn read_record_in(id: &str, reg: &Path) -> Result<Record> {
    let parent = Chain::plain(reg)?;
    read_record_from_dir(id, parent.last())
}

fn read_record_from_dir(id: &str, parent: &File) -> Result<Record> {
    let name = record_name(id)?;
    let f = child(parent, &name, None, true)?;
    reject_link(&f)?;
    let rec: Record = serde_json::from_reader(f).map_err(|_| unsafe_path("登记记录损坏"))?;
    if rec.volume_id != id || local(&rec.root)? != rec.root {
        return Err(unsafe_path("登记身份不匹配"));
    }
    Ok(rec)
}

/// 原子写入正式登记记录：临时文件 -> `sync_all` -> 原子发布（绝不覆盖已有正式记录）。
pub(crate) fn write_record_atomic(parent: &File, rec: &Record) -> Result<()> {
    let target = record_name(&rec.volume_id)?;
    let tmp = format!(".rec-{}.tmp", operation_id());
    let mut temp = child(parent, &tmp, Some(false), false)?;
    let res = (|| -> Result<()> {
        let bytes = serde_json::to_vec(rec).map_err(|_| unsafe_path("无法保存登记记录"))?;
        temp.write_all(&bytes)?;
        temp.sync_all()?;
        publish(&temp, parent, &target)
    })();
    if let Err(mut e) = res {
        if let Err(cleanup) = crate::storage::platform::remove(&temp) {
            e.message
                .push_str(&format!("，临时登记文件清理失败：{cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

pub(crate) fn ensure_dir(p: &Path) -> Result<Chain> {
    let parent = Chain::plain(p.parent().ok_or_else(|| unsafe_path("不允许卷根"))?)?;
    let n = p
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| unsafe_path("目录名无效"))?;
    match child(parent.last(), n, Some(true), false) {
        Ok(_) => (),
        Err(e) if e.code == "TARGET_EXISTS" => (),
        Err(e) => return Err(e.at(p)),
    }
    let dir = Chain::plain(p)?;
    if !dir.last().metadata()?.is_dir() {
        return Err(unsafe_path("目录被占用"));
    }
    Ok(dir)
}

pub(crate) fn entry(host: &File) -> Result<File> {
    child(host, ENTRY, None, false)
}

fn empty(p: &Path) -> Result<()> {
    if fs::read_dir(p)?.next().transpose()?.is_some() {
        return Err(Error::new("TARGET_EXISTS", "preflight", "挂载目录非空").at(p));
    }
    Ok(())
}

impl Record {
    pub(crate) fn image(&self) -> PathBuf {
        self.root.join("storage.vhdx")
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.root.join(ENTRY)
    }

    #[cfg(test)]
    fn check(&self, write: bool) -> Result<(Chain, Disk)> {
        let host = Chain::plain(&self.root)?;
        if id(host.last())? != self.host_id
            || image_info(&self.image())?.0 != self.image_id
            || id(&entry(host.last())?)? != self.entry_id
        {
            return Err(unsafe_path("宿主、镜像或入口已被替换"));
        }
        let disk = Disk::open(&self.image(), write).map_err(|e| e.stage("openImage"))?;
        if disk.identity()? != self.virtual_disk_id || image_info(&self.image())?.0 != self.image_id
        {
            return Err(unsafe_path("虚拟磁盘 ID 不符"));
        }
        Ok((host, disk))
    }

    fn check_readonly(&self) -> Result<(Chain, Option<Disk>)> {
        let host = Chain::plain(&self.root)?;
        if id(host.last())? != self.host_id
            || image_info(&self.image())?.0 != self.image_id
            || id(&entry(host.last())?)? != self.entry_id
        {
            return Err(unsafe_path("宿主、镜像或入口已被替换"));
        }
        match Disk::open(&self.image(), false).map_err(|e| e.stage("openImage")) {
            Ok(disk) => {
                if disk.identity()? != self.virtual_disk_id
                    || image_info(&self.image())?.0 != self.image_id
                {
                    return Err(unsafe_path("虚拟磁盘 ID 不符"));
                }
                Ok((host, Some(disk)))
            }
            // 普通（非管理员）令牌无法打开已附加虚拟磁盘的底层 VHD 句柄；
            // 此时依赖宿主 ID、镜像文件 ID、挂载入口 ID、卷 GUID 与能力核验保证日常只读/受管目录操作安全。
            Err(e) if e.os_code == Some(5) && !is_admin() => Ok((host, None)),
            Err(e) => Err(e),
        }
    }

    #[cfg(test)]
    fn verify(&self, disk: &Disk) -> Result<Capabilities> {
        self.verify_mounted(Some(disk))
    }

    fn verify_mounted(&self, disk: Option<&Disk>) -> Result<Capabilities> {
        if guid(&self.path())? != self.volume_guid {
            return Err(unsafe_path("挂载指向其他卷"));
        }
        if let Some(d) = disk {
            let ext = d.extent(&self.volume_guid)?;
            if let (Some(off), Some(len)) = (self.partition_offset, self.partition_length)
                && ext != (off, len)
            {
                return Err(unsafe_path("卷区段偏移或长度与登记不符"));
            }
        }
        let caps = describe(&self.volume_guid)?;
        if !caps.can_clone() {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "verify",
                "受管卷无法使用块克隆",
            ));
        }
        Ok(caps)
    }

    fn info(&self) -> Result<Volume> {
        ops::build_record_info(self, &RealVolumeOps)
    }
}

fn existing(c: Capabilities) -> Result<Volume> {
    let paths = mounts(&c.volume)?;
    let is_physical_dev_drive = c.can_clone();
    let volume_used_bytes = native::volume_used_bytes(&c.volume);
    Ok(Volume {
        volume_id: c.volume.clone(),
        managed: false,
        mounted: !paths.is_empty(),
        mounts: paths,
        volume_guid: c.volume.clone(),
        capabilities: Some(c),
        image: None,
        virtual_bytes: None,
        volume_used_bytes,
        image_length: None,
        host_allocated_bytes: None,
        host_free_bytes: None,
        virtual_disk_id: None,
        auto_mount: None,
        image_sparse: None,
        is_physical_dev_drive,
    })
}

pub fn list() -> Result<Inventory> {
    list_in(&registry()?)
}

pub(crate) fn list_in(p: &Path) -> Result<Inventory> {
    let mut out = Inventory {
        volumes: vec![],
        errors: vec![],
    };
    if p.try_exists()? {
        let dir = Chain::plain(p)?;
        for file in fs::read_dir(p)? {
            let path = file?.path();
            if path.is_file() && path.extension().is_some_and(|s| s == "json") {
                let key = path.file_stem().unwrap_or_default().to_string_lossy();
                match read_record_in(&key, p).and_then(|r| r.info()) {
                    Ok(v) => out.volumes.push(v),
                    Err(e) => out.errors.push(e.at(path)),
                }
            }
        }
        drop(dir)
    }
    for c in refs()? {
        if !out.volumes.iter().any(|v| v.volume_guid == c.volume) {
            out.volumes.push(existing(c)?)
        }
    }
    Ok(out)
}

pub fn info(id: &str) -> Result<Volume> {
    if id.starts_with(r"\\?\Volume{") {
        return existing(
            refs()?
                .into_iter()
                .find(|c| c.volume == id)
                .ok_or_else(|| unsafe_path("未发现此 ReFS 卷"))?,
        );
    }
    read_record(id)?.info()
}

pub fn create(root: impl AsRef<Path>, size: u64) -> Result<Volume> {
    create_with_sparse_options(root, size, false, true)
}

pub fn create_with_options(root: impl AsRef<Path>, size: u64, auto_mount: bool) -> Result<Volume> {
    create_with_sparse_options(root, size, auto_mount, true)
}

pub fn create_with_sparse_options(
    root: impl AsRef<Path>,
    size: u64,
    auto_mount: bool,
    sparse: bool,
) -> Result<Volume> {
    let collector = crate::stats::OperationCollector::start("volume.create");
    let res = create_with_ops_sparse(root, size, auto_mount, sparse, None, &RealVolumeOps);
    collector.finish_result(&res, |c, vol| {
        c.set_volume_id(&vol.volume_id);
        if let Some(m) = vol.mounts.first() {
            c.set_sample_volume_path(m, true);
        }
    });
    res
}

/// 完整建卷核心实现：带宿主互斥锁、容量预检、分阶段持久化 Operation Journal 与全身份交叉核验。
pub fn create_with_ops(
    root: impl AsRef<Path>,
    size: u64,
    auto_mount: bool,
    home: Option<&Path>,
    ops: &dyn VolumeOps,
) -> Result<Volume> {
    create_with_ops_sparse(root, size, auto_mount, true, home, ops)
}

pub fn create_with_ops_sparse(
    root: impl AsRef<Path>,
    size: u64,
    auto_mount: bool,
    sparse: bool,
    home: Option<&Path>,
    ops: &dyn VolumeOps,
) -> Result<Volume> {
    let root = local(root.as_ref())?;
    let mut stage = "preflight";
    let key = operation_id();
    let image = root.join("storage.vhdx");
    let path = root.join(ENTRY);
    let mut completed: Vec<&'static str> = vec![];
    let mut journal_ctx: Option<(Chain, VolumeJournal)> = None;

    let result = (|| -> Result<Volume> {
        if size < 50 << 30 || !size.is_multiple_of(512) {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "开发卷至少需要 50 GiB，容量按扇区对齐",
            ));
        }
        ops.check_admin()?;

        let reg_path = match home {
            Some(h) => local(h)?,
            None => registry()?,
        };
        let reg = ensure_dir(&reg_path)?;

        // 1. 获取宿主目录建卷互斥锁，防止并发在同一宿主目录建卷
        stage = "lock";
        let _host_lock = HostCreateLock::try_acquire(&reg_path, &root)?.ok_or_else(|| {
            Error::new(
                "TARGET_BUSY",
                "lock",
                "同一宿主目录正在执行建卷或恢复操作，请等待完成后重试",
            )
            .at(&root)
        })?;

        // 2. 宿主目录与容量预检
        stage = "preflight";
        let host = ensure_dir(&root)?;
        let host_caps = ops.host_capabilities(host.last())?;
        if host_caps.file_system != "NTFS" {
            return Err(unsafe_path("需要 NTFS 文件系统的本地宿主目录").at(&root));
        }
        let cap_report = capacity::evaluate_host_for_create(&root, host_caps.free_bytes);
        if cap_report.blocked {
            let msg = cap_report
                .issues
                .iter()
                .find(|i| i.severity == CapacityRisk::Blocked)
                .map(|i| i.message.clone())
                .unwrap_or_else(|| "需要可用空间至少 1 GiB 的 NTFS 宿主".into());
            let mut err = Error::new("DISK_FULL", "preflight", msg).at(&root);
            err.data = Some(Box::new(serde_json::json!(cap_report)));
            return Err(err);
        }
        absent(host.last(), "storage.vhdx")?;
        absent(reg.last(), &record_name(&key)?)?;
        let dir = ensure_dir(&path)?;
        empty(&path)?;
        let entry_id: ObjectId = id(dir.last())?.into();
        let host_id: ObjectId = id(host.last())?.into();

        // 3. 在产生任何磁盘副作用前，持久化初始 Operation Journal（Creating）
        let jdir_chain = ensure_dir(&journals_dir(&reg_path))?;
        let mut j = VolumeJournal::new_creating(
            key.clone(),
            key.clone(),
            root.clone(),
            image.clone(),
            path.clone(),
            host_id,
            entry_id,
            size,
            auto_mount,
        );
        j.sparse = sparse;
        journal::save_journal(jdir_chain.last(), &j)?;
        journal_ctx = Some((jdir_chain, j));
        ops.after_stage(VolumeStage::Creating)?;

        // 4. 创建 VHDX（Created；默认启用稀疏属性以支持读写挂载期在线自动回收）
        stage = "create";
        let disk = ops.create_vhdx_with_sparse(&image, size, sparse)?;
        completed.push("create");
        let image_id = ops.image_info(&image)?.0;
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.image_id = Some(image_id);
            j.advance(
                VolumeStage::Created,
                "已创建 VHDX 镜像但尚未附加；若中断可运行 yugfs volume recover 诊断",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Created)?;

        // 5. 附加 VHDX（Attached）
        stage = "attach";
        disk.attach()?;
        completed.push("attach");
        let identity = disk.identity()?;
        if ops.image_info(&image)?.0 != image_id {
            return Err(unsafe_path("镜像已被替换"));
        }
        let disk_number = disk.wait_disk_number()?;
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.virtual_disk_id = Some(identity.clone());
            j.disk_number = Some(disk_number);
            j.advance(
                VolumeStage::Attached,
                "已附加虚拟磁盘但尚未初始化；若中断可运行 yugfs volume recover 诊断",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Attached)?;

        // 6. 初始化为 GPT（Initialized）
        stage = "initialize";
        disk.initialize_gpt(disk_number, size, &identity)?;
        completed.push("initialize");
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.advance(
                VolumeStage::Initialized,
                "已初始化为 GPT 但尚未分区；若中断可运行 yugfs volume recover 诊断",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Initialized)?;

        // 7. 创建主数据分区并核验空白卷区段（Partitioned）
        stage = "partition";
        let part = disk.create_partition(disk_number, size, &identity)?;
        completed.push("partition");
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.volume_guid = Some(part.volume_guid.clone());
            j.partition_offset = Some(part.partition_offset);
            j.partition_length = Some(part.partition_length);
            j.advance(
                VolumeStage::Partitioned,
                "已创建 GPT 数据分区但尚未格式化；若中断可运行 yugfs volume recover 诊断",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Partitioned)?;

        // 8. 格式化为 ReFS Dev Drive（Formatted）
        stage = "format";
        disk.format_refs(
            disk_number,
            size,
            &identity,
            &part.volume_guid,
            (part.partition_offset, part.partition_length),
        )?;
        completed.push("format");
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.advance(
                VolumeStage::Formatted,
                "已格式化为 ReFS 但尚未挂载；若中断可运行 yugfs volume recover 诊断",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Formatted)?;

        // 9. 挂载到受管入口（Mounted）
        stage = "mount";
        let ext_before_mount = disk.extent(&part.volume_guid)?;
        if ext_before_mount != (part.partition_offset, part.partition_length) {
            return Err(unsafe_path("挂载前磁盘区段发生变化"));
        }
        empty(&path)?;
        ops.mount_volume(&path, &part.volume_guid)?;
        completed.push("mount");
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.advance(
                VolumeStage::Mounted,
                "卷已挂载但尚未完成最终验证与登记；若中断可运行 yugfs volume recover 核验并补齐登记",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Mounted)?;

        // 10. 全面验证所有对象身份、区段与 ReFS 块克隆能力（Validating）
        stage = "verify";
        if id(host.last())? != host_id.into()
            || ops.image_info(&image)?.0 != image_id
            || id(dir.last())? != entry_id.into()
            || disk.identity()? != identity
        {
            return Err(unsafe_path(
                "验证阶段宿主、镜像、入口或虚拟磁盘身份发生变化",
            ));
        }
        if !ops
            .mount_point_guid(&path)?
            .eq_ignore_ascii_case(&part.volume_guid)
        {
            return Err(unsafe_path("挂载指向其他卷"));
        }
        let ext_after_mount = disk.extent(&part.volume_guid)?;
        if ext_after_mount != (part.partition_offset, part.partition_length) {
            return Err(unsafe_path("验证阶段卷区段发生变化"));
        }
        let caps = ops.describe_volume(&part.volume_guid)?;
        if !caps.can_clone() {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "verify",
                "受管卷无法使用块克隆",
            ));
        }
        completed.push("verify");
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.advance(
                VolumeStage::Validating,
                "全部对象身份与 ReFS 块克隆能力已验证通过，等待写入正式登记记录；若此时中断可运行 yugfs volume recover 安全补齐登记",
            );
            journal::save_journal(jdir.last(), j)?;
        }
        ops.after_stage(VolumeStage::Validating)?;

        drop(dir);
        drop(disk);

        // 11. 写入正式登记记录 <volume_id>.json（原子发布，不覆盖）
        stage = "register";
        let rec = Record {
            volume_id: key.clone(),
            root: root.clone(),
            host_id: host_id.into(),
            image_id: image_id.into(),
            entry_id: entry_id.into(),
            virtual_disk_id: identity,
            volume_guid: part.volume_guid,
            virtual_bytes: size,
            partition_offset: Some(part.partition_offset),
            partition_length: Some(part.partition_length),
            sparse: ops.image_sparse(&image).or(Some(sparse)),
        };
        if let Err(e) = ops
            .before_write_record(&reg_path, &rec.volume_id)
            .and_then(|_| write_record_atomic(reg.last(), &rec))
        {
            if let Some((ref jdir, ref mut j)) = journal_ctx {
                j.mark_failed(
                    VolumeStage::RecoveryRequired,
                    &e,
                    "卷已挂载并完成身份验证，但正式登记记录写入失败；解除故障后运行 yugfs volume recover 可幂等补齐登记",
                );
                let _ = journal::save_journal(jdir.last(), j);
            }
            return Err(e);
        }
        completed.push("register");

        // 12. 正式登记落盘成功 -> 标记 Ready 并安全清理操作日志
        if let Some((ref jdir, ref mut j)) = journal_ctx {
            j.advance(VolumeStage::Ready, "正式登记已写入完成");
            let _ = journal::save_journal(jdir.last(), j);
            let _ = journal::delete_journal(jdir.last(), &j.operation_id);
        }
        journal_ctx = None;

        if auto_mount {
            stage = "automount";
            ops.register_auto_mount(&rec.volume_id, &rec.root, &reg_path)?;
            completed.push("automount");
        }
        stage = "reopen";
        ops::build_record_info(&rec, ops)
    })();

    result.map_err(|mut e| {
        // 模拟硬崩溃（INJECTED_CRASH）时保留崩溃前最后一次已落盘的 journal 原样，不改写为 Failed
        if e.code != "INJECTED_CRASH"
            && let Some((ref jdir, ref mut j)) = journal_ctx
            && j.stage != VolumeStage::RecoveryRequired
        {
            let target_stage = if j.passed_validation() {
                VolumeStage::RecoveryRequired
            } else {
                VolumeStage::Failed
            };
            j.mark_failed(
                target_stage,
                &e,
                format!("建卷在 {stage} 阶段失败；请运行 yugfs volume recover --dry-run 核查现场"),
            );
            let _ = journal::save_journal(jdir.last(), j);
        }
        if e.code != "INVALID_ARGUMENT" {
            e.stage = stage;
        }
        if e.data.is_none() {
            e.data = Some(Box::new(serde_json::json!({
                "volumeId": key,
                "stage": stage,
                "completed": completed,
                "image": image,
                "mount": path,
            })));
        }
        e
    })
}

pub fn mount(id: &str) -> Result<Volume> {
    let mut collector = crate::stats::OperationCollector::start("volume.mount");
    collector.set_volume_id(id);
    let res = registry().and_then(|reg| mount_in(id, reg));
    collector.finish_result(&res, |c, vol| {
        c.set_volume_id(&vol.volume_id);
        if let Some(m) = vol.mounts.first() {
            c.set_sample_volume_path(m, true);
        }
    });
    res
}

pub fn info_in_with_ops(id: &str, home: impl AsRef<Path>, ops: &dyn VolumeOps) -> Result<Volume> {
    let reg_path = local(home.as_ref())?;
    let rec = read_record_in(id, &reg_path)?;
    ops::build_record_info(&rec, ops)
}

pub fn mount_in(id: &str, home: impl AsRef<Path>) -> Result<Volume> {
    mount_in_with_ops(id, home, &RealVolumeOps)
}

pub fn mount_in_with_ops(id: &str, home: impl AsRef<Path>, ops: &dyn VolumeOps) -> Result<Volume> {
    let reg_path = local(home.as_ref())?;
    let rec = read_record_in(id, &reg_path)?;
    let mut completed = vec![];
    let mut stage = "preflight";
    let result = (|| -> Result<Volume> {
        ops.check_admin()?;
        let host = Chain::plain(&rec.root)?;
        if crate::storage::platform::id(host.last())? != rec.host_id
            || ops.image_info(&rec.image())?.0 != rec.image_id.clone().into()
            || crate::storage::platform::id(&entry(host.last())?)? != rec.entry_id
        {
            return Err(unsafe_path("宿主、镜像或入口已被替换"));
        }
        let disk = ops
            .open_disk(&rec.image(), true)
            .map_err(|e| e.stage("openImage"))?;
        if disk.identity()? != rec.virtual_disk_id
            || ops.image_info(&rec.image())?.0 != rec.image_id.clone().into()
        {
            return Err(unsafe_path("虚拟磁盘 ID 不符"));
        }
        let dir = entry(host.last())?;
        let has_mount_point = ops.is_mount_point(&rec.path(), &dir)?;
        let need_attach = if has_mount_point {
            if !ops
                .mount_point_guid(&rec.path())?
                .eq_ignore_ascii_case(&rec.volume_guid)
            {
                return Err(unsafe_path("挂载指向其他卷"));
            }
            match disk.disk_number() {
                Ok(_) => {
                    let ext = disk.extent(&rec.volume_guid)?;
                    if let (Some(off), Some(len)) = (rec.partition_offset, rec.partition_length)
                        && ext != (off, len)
                    {
                        return Err(unsafe_path("卷区段偏移或长度与登记不符"));
                    }
                    if !ops.describe_volume(&rec.volume_guid)?.can_clone() {
                        return Err(Error::new(
                            "CLONE_UNSUPPORTED",
                            "verify",
                            "受管卷无法使用块克隆",
                        ));
                    }
                    drop(dir);
                    drop(disk);
                    return ops::build_record_info(&rec, ops);
                }
                // Windows 重启后 VHDX 自动分离，但 NTFS 上的目录挂载点仍持久化保留；
                // 已核验挂载点指向本卷 GUID 后，直接重新附加 VHDX 即可让原有挂载点恢复生效。
                Err(e) if ops::is_detached_disk_error(&e) => true,
                Err(e) => return Err(e),
            }
        } else {
            empty(&rec.path())?;
            match disk.disk_number() {
                Err(e) if ops::is_detached_disk_error(&e) => true,
                Err(e) => return Err(e),
                Ok(_) => false,
            }
        };
        if need_attach {
            stage = "attach";
            disk.attach()?;
            completed.push("attach");
        }
        stage = "verify";
        let ext = wait(|| disk.extent(&rec.volume_guid))?;
        if let (Some(off), Some(len)) = (rec.partition_offset, rec.partition_length)
            && ext != (off, len)
        {
            return Err(unsafe_path("重挂前卷区段偏移或长度与登记不符"));
        }
        if !ops.describe_volume(&rec.volume_guid)?.can_clone()
            || disk.identity()? != rec.virtual_disk_id
        {
            return Err(unsafe_path("重挂前能力或身份不匹配"));
        }
        if !has_mount_point {
            empty(&rec.path())?;
            stage = "mount";
            ops.mount_volume(&rec.path(), &rec.volume_guid)?;
            completed.push("mount");
        }
        stage = "verify";
        if !ops
            .mount_point_guid(&rec.path())?
            .eq_ignore_ascii_case(&rec.volume_guid)
        {
            return Err(unsafe_path("挂载指向其他卷"));
        }
        let ext_after = disk.extent(&rec.volume_guid)?;
        if let (Some(off), Some(len)) = (rec.partition_offset, rec.partition_length)
            && ext_after != (off, len)
        {
            return Err(unsafe_path("卷区段偏移或长度与登记不符"));
        }
        if !ops.describe_volume(&rec.volume_guid)?.can_clone() {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "verify",
                "受管卷无法使用块克隆",
            ));
        }
        drop(dir);
        drop(disk);
        ops::build_record_info(&rec, ops)
    })();
    result.map_err(|mut e| {
        e.stage = stage;
        let detail = serde_json::json!({
            "stage": stage,
            "completed": completed,
            "volumeId": id,
            "image": rec.image(),
            "mount": rec.path()
        });
        e.data = Some(Box::new(detail));
        e
    })
}

pub(crate) fn verified_root(p: &Path, entry: &File) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let host = p.parent().ok_or_else(|| unsafe_path("挂载入口缺少宿主"))?;
    let reg = registry()?;
    let _pin = Chain::plain(&reg).map_err(|_| unsafe_path("受管入口没有可用的登记目录"))?;
    let mut found = None;
    for f in fs::read_dir(reg)? {
        let path = f?.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            let key = path.file_stem().unwrap_or_default().to_string_lossy();
            let rec = read_record(&key)?;
            if rec.root.as_os_str().eq_ignore_ascii_case(host.as_os_str()) {
                if found.is_some() {
                    return Err(unsafe_path("受管入口登记冲突"));
                }
                found = Some(rec)
            }
        }
    }
    let rec = found.ok_or_else(|| unsafe_path("入口未登记或路径不符").at(p))?;
    if id(entry)? != rec.entry_id || !is_link(entry)? {
        return Err(unsafe_path("挂载入口已替换或脱挂"));
    }
    let (_host, disk) = rec.check_readonly()?;
    rec.verify_mounted(disk.as_ref())?;
    let root = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(0x02000000)
        .open(&rec.volume_guid)?;
    if capabilities(&root)?.volume != rec.volume_guid {
        return Err(unsafe_path("真实卷已改变"));
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "仅显式授权的测试镜像，验证安全卸载、脱挂拒绝和重挂"]
    fn remount() {
        let key = std::env::var("YUGFS_TEST_ID").unwrap();
        let rec = read_record(&key).unwrap();
        assert_eq!(
            std::env::var("YUGFS_DETACH_VIRTUAL_ID").unwrap(),
            rec.virtual_disk_id
        );
        // 错误登记数据不得获得挂载权限。只改变内存副本。
        let mut wrong = read_record(&key).unwrap();
        wrong.virtual_disk_id.push('0');
        assert_eq!(wrong.check(false).err().unwrap().code, "PATH_UNSAFE");
        let path = rec.path();
        let marker = path.join(operation_id());
        let content = vec![77u8; 65539];
        let (_host, disk) = rec.check(true).unwrap();
        rec.verify(&disk).unwrap();
        wrong.volume_guid.push('0');
        assert_eq!(wrong.verify(&disk).unwrap_err().code, "PATH_UNSAFE");
        let mut busy = File::create_new(&marker).unwrap();
        busy.write_all(&content).unwrap();
        busy.sync_all().unwrap();
        let err = disk.safely_detach(&rec.volume_guid, &path).unwrap_err();
        assert_eq!(err.stage, "lock");
        drop(busy);
        disk.safely_detach(&rec.volume_guid, &path).unwrap();
        drop(disk);
        empty(&path).unwrap();
        let result = Engine::new()
            .clone_path(std::env::current_exe().unwrap(), path.join("blocked"))
            .mode(CloneMode::Auto)
            .run();
        assert_eq!(result.unwrap_err().code, "PATH_UNSAFE");
        empty(&path).unwrap();
        assert!(!info(&key).unwrap().mounted);
        // 已脱挂时验证同名替换以及非空入口均不会触发附加。
        let old = rec.root.join(operation_id());
        fs::rename(&path, &old).unwrap();
        fs::create_dir(&path).unwrap();
        let replaced = mount(&key).unwrap_err();
        fs::remove_dir(&path).unwrap();
        fs::rename(&old, &path).unwrap();
        assert_eq!(replaced.code, "PATH_UNSAFE");
        let occupied = path.join(operation_id());
        File::create_new(&occupied)
            .unwrap()
            .write_all(b"sentinel")
            .unwrap();
        let conflict = mount(&key).unwrap_err();
        assert_eq!(conflict.code, "TARGET_EXISTS");
        assert_eq!(fs::read(&occupied).unwrap(), b"sentinel");
        fs::remove_file(occupied).unwrap();
        assert!(mount(&key).unwrap().mounted);
        assert_eq!(fs::read(&marker).unwrap(), content);
        fs::remove_file(marker).unwrap();
        if std::env::var("YUGFS_LEAVE_DETACHED").as_deref() == Ok("1") {
            let (_host, disk) = rec.check(true).unwrap();
            rec.verify(&disk).unwrap();
            disk.safely_detach(&rec.volume_guid, &path).unwrap();
            drop(disk);
            empty(&path).unwrap();
            assert!(!info(&key).unwrap().mounted);
        }
    }
}
