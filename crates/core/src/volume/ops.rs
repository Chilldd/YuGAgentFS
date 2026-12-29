//! 卷管理底层操作抽象：生产环境由 `RealVolumeOps` 直接调用原生 VHD / WMI / FileSystem API，
//! 故障注入与恢复测试通过受控 Mock 实现全部 14 类中断与身份异常场景，不触发真实大容量磁盘破坏操作。
use super::{
    AutoMount, Record, automount,
    journal::{ObjectId, VolumeStage},
    native::{self, Disk},
    provider, wait,
};
use crate::{Capabilities, Result, storage::platform::*};
use serde::{Deserialize, Serialize};
use std::{fs::File, path::Path};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskPartitionInfo {
    pub gpt_type: String,
    pub offset: u64,
    pub length: u64,
    pub volume_guid: Option<String>,
    pub file_system: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachedDiskInfo {
    pub disk_number: u32,
    pub bus_type: u64,
    pub size: u64,
    pub partition_style: u64,
    pub partitions: Vec<DiskPartitionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionCreated {
    pub volume_guid: String,
    pub partition_offset: u64,
    pub partition_length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostVolumeInfo {
    pub file_system: String,
    pub free_bytes: Option<u64>,
}

pub trait DiskSession {
    fn identity(&self) -> Result<String>;
    fn disk_number(&self) -> Result<u32>;
    fn wait_disk_number(&self) -> Result<u32> {
        wait(|| self.disk_number())
    }
    fn extent(&self, volume_guid: &str) -> Result<(u64, u64)>;
    fn attach(&self) -> Result<()>;
    fn initialize_gpt(&self, disk_number: u32, size: u64, identity: &str) -> Result<()>;
    fn create_partition(
        &self,
        disk_number: u32,
        size: u64,
        identity: &str,
    ) -> Result<PartitionCreated>;
    fn format_refs(
        &self,
        disk_number: u32,
        size: u64,
        identity: &str,
        volume_guid: &str,
        expected_extent: (u64, u64),
    ) -> Result<()>;
    /// 只读探测当前虚拟磁盘是否已附加以及其总线类型、分区表与分区信息（绝不执行写操作）。
    fn inspect_attached(&self) -> Result<Option<AttachedDiskInfo>>;
}

pub trait VolumeOps {
    fn check_admin(&self) -> Result<()>;
    fn is_admin(&self) -> bool;
    fn host_capabilities(&self, host_dir: &File) -> Result<HostVolumeInfo>;
    fn image_info(&self, vhdx_path: &Path) -> Result<(ObjectId, u64, u64)>;
    fn image_sparse(&self, _vhdx_path: &Path) -> Option<bool> {
        None
    }
    fn volume_used_bytes(&self, _volume_guid: &str) -> Option<u64> {
        None
    }
    fn create_vhdx(&self, vhdx_path: &Path, size: u64) -> Result<Box<dyn DiskSession>>;
    fn create_vhdx_with_sparse(
        &self,
        vhdx_path: &Path,
        size: u64,
        _sparse: bool,
    ) -> Result<Box<dyn DiskSession>> {
        self.create_vhdx(vhdx_path, size)
    }
    fn open_disk(&self, vhdx_path: &Path, write: bool) -> Result<Box<dyn DiskSession>>;
    fn is_mount_point(&self, mount_path: &Path, entry_file: &File) -> Result<bool>;
    fn mount_volume(&self, mount_path: &Path, volume_guid: &str) -> Result<()>;
    fn mount_point_guid(&self, mount_path: &Path) -> Result<String>;
    fn describe_volume(&self, volume_guid: &str) -> Result<Capabilities>;
    fn volume_mounts(&self, volume_guid: &str) -> Result<Vec<String>>;
    fn list_refs_volumes(&self) -> Result<Vec<Capabilities>>;
    fn register_auto_mount(&self, volume_id: &str, root: &Path, reg_path: &Path) -> Result<()>;
    fn auto_mount_status(&self, volume_id: &str) -> Option<AutoMount>;

    /// 在写入正式 `<volume_id>.json` 前触发的钩子（仅用于故障注入测试，生产环境默认直接通过）。
    fn before_write_record(&self, _reg_path: &Path, _volume_id: &str) -> Result<()> {
        Ok(())
    }

    /// 在某个阶段完成并持久化 journal 后触发的钩子（返回 code="INJECTED_CRASH" 可模拟硬崩溃中断）。
    fn after_stage(&self, _stage: VolumeStage) -> Result<()> {
        Ok(())
    }
}

pub struct RealDiskSession(Disk);

impl DiskSession for RealDiskSession {
    fn identity(&self) -> Result<String> {
        self.0.identity()
    }

    fn disk_number(&self) -> Result<u32> {
        self.0.number()
    }

    fn extent(&self, volume_guid: &str) -> Result<(u64, u64)> {
        self.0.extent(volume_guid)
    }

    fn attach(&self) -> Result<()> {
        self.0.attach()
    }

    fn initialize_gpt(&self, disk_number: u32, size: u64, identity: &str) -> Result<()> {
        provider::initialize_gpt(&self.0, disk_number, size, identity)
    }

    fn create_partition(
        &self,
        disk_number: u32,
        size: u64,
        identity: &str,
    ) -> Result<PartitionCreated> {
        provider::create_partition(&self.0, disk_number, size, identity)
    }

    fn format_refs(
        &self,
        disk_number: u32,
        size: u64,
        identity: &str,
        volume_guid: &str,
        expected_extent: (u64, u64),
    ) -> Result<()> {
        provider::format_refs(
            &self.0,
            disk_number,
            size,
            identity,
            volume_guid,
            expected_extent,
        )
    }

    fn inspect_attached(&self) -> Result<Option<AttachedDiskInfo>> {
        provider::inspect_attached_disk(&self.0)
    }
}

pub struct RealVolumeOps;

impl VolumeOps for RealVolumeOps {
    fn check_admin(&self) -> Result<()> {
        native::admin()
    }

    fn is_admin(&self) -> bool {
        native::admin().is_ok()
    }

    fn host_capabilities(&self, host_dir: &File) -> Result<HostVolumeInfo> {
        let caps = capabilities(host_dir)?;
        Ok(HostVolumeInfo {
            file_system: caps.file_system,
            free_bytes: caps.free_bytes,
        })
    }

    fn image_info(&self, vhdx_path: &Path) -> Result<(ObjectId, u64, u64)> {
        let (fid, len, alloc) = native::image_info(vhdx_path)?;
        Ok((fid.into(), len, alloc))
    }

    fn image_sparse(&self, vhdx_path: &Path) -> Option<bool> {
        native::image_sparse(vhdx_path).ok()
    }

    fn volume_used_bytes(&self, volume_guid: &str) -> Option<u64> {
        native::volume_used_bytes(volume_guid)
    }

    fn create_vhdx(&self, vhdx_path: &Path, size: u64) -> Result<Box<dyn DiskSession>> {
        Ok(Box::new(RealDiskSession(Disk::create(vhdx_path, size)?)))
    }

    fn create_vhdx_with_sparse(
        &self,
        vhdx_path: &Path,
        size: u64,
        sparse: bool,
    ) -> Result<Box<dyn DiskSession>> {
        Ok(Box::new(RealDiskSession(Disk::create_with_sparse(
            vhdx_path, size, sparse,
        )?)))
    }

    fn open_disk(&self, vhdx_path: &Path, write: bool) -> Result<Box<dyn DiskSession>> {
        Ok(Box::new(RealDiskSession(Disk::open(vhdx_path, write)?)))
    }

    fn is_mount_point(&self, _mount_path: &Path, entry_file: &File) -> Result<bool> {
        is_link(entry_file)
    }

    fn mount_volume(&self, mount_path: &Path, volume_guid: &str) -> Result<()> {
        native::mount(mount_path, volume_guid)
    }

    fn mount_point_guid(&self, mount_path: &Path) -> Result<String> {
        native::guid(mount_path)
    }

    fn describe_volume(&self, volume_guid: &str) -> Result<Capabilities> {
        describe(volume_guid)
    }

    fn volume_mounts(&self, volume_guid: &str) -> Result<Vec<String>> {
        native::mounts(volume_guid)
    }

    fn list_refs_volumes(&self) -> Result<Vec<Capabilities>> {
        native::refs()
    }

    fn register_auto_mount(&self, volume_id: &str, root: &Path, reg_path: &Path) -> Result<()> {
        let rec = super::read_record_in(volume_id, reg_path)?;
        debug_assert_eq!(rec.root, root);
        let exe = std::env::current_exe()?;
        automount::register_for_record(&rec, reg_path, &exe)?;
        Ok(())
    }

    fn auto_mount_status(&self, volume_id: &str) -> Option<AutoMount> {
        automount::status_optional(volume_id)
    }
}

pub(super) fn is_detached_disk_error(err: &crate::Error) -> bool {
    matches!(err.os_code, Some(2 | 55 | 1167 | 1168))
}

pub(super) fn is_offline_volume_error(err: &crate::Error) -> bool {
    err.code == "VOLUME_NOT_READY" || matches!(err.os_code, Some(2 | 3 | 21 | 55 | 1167 | 1168))
}

pub(super) fn build_record_info(rec: &Record, ops: &dyn VolumeOps) -> Result<super::Volume> {
    let mut volume = probe_record(rec, ops)?;
    if volume.mounted {
        volume.mounts = ops.volume_mounts(&rec.volume_guid)?;
    }
    volume.auto_mount = ops.auto_mount_status(&rec.volume_id);
    Ok(volume)
}

/// 容量预检和卷详情共用身份校验，只有详情需要枚举挂载点和查询计划任务。
pub(super) fn probe_record(rec: &Record, ops: &dyn VolumeOps) -> Result<super::Volume> {
    let host = Chain::plain(&rec.root)?;
    if id(host.last())? != rec.host_id
        || ops.image_info(&rec.image())?.0 != rec.image_id.clone().into()
        || id(&super::entry(host.last())?)? != rec.entry_id
    {
        return Err(crate::unsafe_path("宿主、镜像或入口已被替换"));
    }
    let disk = match ops.open_disk(&rec.image(), false) {
        Ok(disk) => {
            if disk.identity()? != rec.virtual_disk_id
                || ops.image_info(&rec.image())?.0 != rec.image_id.clone().into()
            {
                return Err(crate::unsafe_path("虚拟磁盘 ID 不符"));
            }
            Some(disk)
        }
        Err(e) if e.os_code == Some(5) && !ops.is_admin() => None,
        Err(e) => return Err(e.stage("openImage")),
    };
    let entry_file = super::entry(host.last())?;
    let has_mount_point = ops.is_mount_point(&rec.path(), &entry_file)?;
    let (mounted, caps) = if has_mount_point {
        if !ops
            .mount_point_guid(&rec.path())?
            .eq_ignore_ascii_case(&rec.volume_guid)
        {
            return Err(crate::unsafe_path("挂载指向其他卷"));
        }
        // Windows 重启会自动分离 VHDX，但 NTFS 上的目录挂载点会持久化保留；
        // 在挂载点目标 GUID 已确认指向本卷的前提下，再核对虚拟磁盘/卷是否在线，避免把重启脱挂误判为探针故障。
        let detached = match disk.as_deref() {
            Some(d) => match d.disk_number() {
                Ok(_) => false,
                Err(e) if is_detached_disk_error(&e) => true,
                Err(e) => return Err(e),
            },
            None => false,
        };
        if detached {
            (false, None)
        } else {
            if let Some(d) = disk.as_deref() {
                let ext = d.extent(&rec.volume_guid)?;
                if let (Some(off), Some(len)) = (rec.partition_offset, rec.partition_length)
                    && ext != (off, len)
                {
                    return Err(crate::unsafe_path("卷区段偏移或长度与登记不符"));
                }
            }
            match ops.describe_volume(&rec.volume_guid) {
                Ok(c) => {
                    if !c.can_clone() {
                        return Err(crate::Error::new(
                            "CLONE_UNSUPPORTED",
                            "verify",
                            "受管卷无法使用块克隆",
                        ));
                    }
                    (true, Some(c))
                }
                Err(e) if disk.is_none() && is_offline_volume_error(&e) => (false, None),
                Err(e) => return Err(e),
            }
        }
    } else {
        (false, None)
    };
    let (_, len, alloc) = ops.image_info(&rec.image())?;
    let image_sparse = ops.image_sparse(&rec.image()).or(rec.sparse);
    let host_caps = ops.host_capabilities(host.last())?;
    let volume_used_bytes = if mounted {
        ops.volume_used_bytes(&rec.volume_guid).or_else(|| {
            caps.as_ref()
                .and_then(|c| c.free_bytes.map(|f| rec.virtual_bytes.saturating_sub(f)))
        })
    } else {
        None
    };
    Ok(super::Volume {
        volume_id: rec.volume_id.clone(),
        managed: true,
        mounted,
        mounts: vec![],
        capabilities: caps,
        image: Some(rec.image()),
        virtual_bytes: Some(rec.virtual_bytes),
        volume_used_bytes,
        image_length: Some(len),
        host_allocated_bytes: Some(alloc),
        host_free_bytes: host_caps.free_bytes,
        virtual_disk_id: Some(rec.virtual_disk_id.clone()),
        volume_guid: rec.volume_guid.clone(),
        auto_mount: None,
        image_sparse,
        is_physical_dev_drive: false,
    })
}
