//! 只管理本工具新建并登记的动态 VHDX。挂载路径和镜像身份每次重新验证。
mod automount;
mod native;
mod provider;
use crate::{storage::platform::*, *};
pub use automount::{
    AutoMount, auto_mount_status, disable_auto_mount, enable_auto_mount, enable_auto_mount_with_exe,
};
use native::*;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
const ENTRY: &str = crate::MOUNT_NAME;
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    volume_id: String,
    root: PathBuf,
    host_id: Id,
    image_id: Id,
    entry_id: Id,
    virtual_disk_id: String,
    volume_guid: String,
    virtual_bytes: u64,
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
    pub image_length: Option<u64>,
    pub host_allocated_bytes: Option<u64>,
    pub host_free_bytes: Option<u64>,
    pub virtual_disk_id: Option<String>,
    pub volume_guid: String,
    pub auto_mount: Option<AutoMount>,
}
pub fn is_admin() -> bool {
    native::admin().is_ok()
}
#[derive(Debug, Serialize)]
pub struct Inventory {
    pub volumes: Vec<Volume>,
    pub errors: Vec<Error>,
}
fn wait<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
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
fn record_name(id: &str) -> Result<String> {
    if id.is_empty() || !id.bytes().all(|v| v.is_ascii_hexdigit() || v == b'-') {
        return Err(unsafe_path("卷 ID 无效"));
    }
    Ok(format!("{id}.json"))
}
fn read_record(id: &str) -> Result<Record> {
    read_record_in(id, &registry()?)
}
fn read_record_in(id: &str, reg: &Path) -> Result<Record> {
    let name = record_name(id)?;
    let parent = Chain::plain(reg)?;
    let f = child(parent.last(), &name, None, true)?;
    reject_link(&f)?;
    let rec: Record = serde_json::from_reader(f).map_err(|_| unsafe_path("登记记录损坏"))?;
    if rec.volume_id != id || local(&rec.root)? != rec.root {
        return Err(unsafe_path("登记身份不匹配"));
    }
    Ok(rec)
}
fn write_record(parent: &File, rec: &Record) -> Result<()> {
    let mut file = child(parent, &record_name(&rec.volume_id)?, Some(false), false)?;
    file.write_all(&serde_json::to_vec(rec).map_err(|_| unsafe_path("无法保存登记记录"))?)?;
    file.sync_all()?;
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
fn entry(host: &File) -> Result<File> {
    child(host, ENTRY, None, false)
}
fn empty(p: &Path) -> Result<()> {
    if fs::read_dir(p)?.next().transpose()?.is_some() {
        return Err(Error::new("TARGET_EXISTS", "preflight", "挂载目录非空").at(p));
    }
    Ok(())
}
impl Record {
    fn image(&self) -> PathBuf {
        self.root.join("storage.vhdx")
    }
    fn path(&self) -> PathBuf {
        self.root.join(ENTRY)
    }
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
    fn verify(&self, disk: &Disk) -> Result<Capabilities> {
        self.verify_mounted(Some(disk))
    }
    fn verify_mounted(&self, disk: Option<&Disk>) -> Result<Capabilities> {
        if guid(&self.path())? != self.volume_guid {
            return Err(unsafe_path("挂载指向其他卷"));
        }
        if let Some(d) = disk {
            d.extent(&self.volume_guid)?;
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
        let (host, disk) = self.check_readonly()?;
        let mounted = is_link(&entry(host.last())?)?;
        let caps = if mounted {
            Some(self.verify_mounted(disk.as_ref())?)
        } else {
            None
        };
        let (_, len, alloc) = image_info(&self.image())?;
        Ok(Volume {
            volume_id: self.volume_id.clone(),
            managed: true,
            mounted,
            mounts: if mounted {
                mounts(&self.volume_guid)?
            } else {
                vec![]
            },
            capabilities: caps,
            image: Some(self.image()),
            virtual_bytes: Some(self.virtual_bytes),
            image_length: Some(len),
            host_allocated_bytes: Some(alloc),
            host_free_bytes: capabilities(host.last())?.free_bytes,
            virtual_disk_id: Some(self.virtual_disk_id.clone()),
            volume_guid: self.volume_guid.clone(),
            auto_mount: automount::status_optional(&self.volume_id),
        })
    }
}
fn existing(c: Capabilities) -> Result<Volume> {
    let paths = mounts(&c.volume)?;
    Ok(Volume {
        volume_id: c.volume.clone(),
        managed: false,
        mounted: !paths.is_empty(),
        mounts: paths,
        volume_guid: c.volume.clone(),
        capabilities: Some(c),
        image: None,
        virtual_bytes: None,
        image_length: None,
        host_allocated_bytes: None,
        host_free_bytes: None,
        virtual_disk_id: None,
        auto_mount: None,
    })
}
pub fn list() -> Result<Inventory> {
    let mut out = Inventory {
        volumes: vec![],
        errors: vec![],
    };
    let p = registry()?;
    if p.try_exists()? {
        let dir = Chain::plain(&p)?;
        for file in fs::read_dir(&p)? {
            let path = file?.path();
            if path.extension().is_some_and(|s| s == "json") {
                let key = path.file_stem().unwrap_or_default().to_string_lossy();
                match read_record(&key).and_then(|r| r.info()) {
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
    create_with_options(root, size, false)
}
pub fn create_with_options(root: impl AsRef<Path>, size: u64, auto_mount: bool) -> Result<Volume> {
    let root = local(root.as_ref())?;
    let mut stage = "preflight";
    let key = operation_id();
    let image = root.join("storage.vhdx");
    let path = root.join(ENTRY);
    let mut completed = vec![];
    let result = (|| -> Result<Volume> {
        if size < 50 << 30 || !size.is_multiple_of(512) {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "开发卷至少需要 50 GiB，容量按扇区对齐",
            ));
        }
        admin()?;
        let host = ensure_dir(&root)?;
        let caps = capabilities(host.last())?;
        if caps.file_system != "NTFS" || caps.free_bytes.is_none_or(|n| n < 1 << 30) {
            return Err(unsafe_path("需要可用空间至少 1 GiB 的 NTFS 宿主"));
        }
        absent(host.last(), "storage.vhdx")?;
        let reg_path = registry()?;
        let reg = ensure_dir(&reg_path)?;
        absent(reg.last(), &record_name(&key)?)?;
        let dir = ensure_dir(&path)?;
        empty(&path)?;
        let entry_id = id(dir.last())?;
        let host_id = id(host.last())?;
        stage = "create";
        let disk = Disk::create(&image, size)?;
        completed.push("create");
        let image_id = image_info(&image)?.0;
        stage = "attach";
        disk.attach()?;
        completed.push("attach");
        let identity = disk.identity()?;
        if image_info(&image)?.0 != image_id {
            return Err(unsafe_path("镜像已被替换"));
        }
        let guid = provider::prepare(&disk, size, &identity, &mut stage, &mut completed)?;
        stage = "mount";
        let rec = Record {
            volume_id: key.clone(),
            root: root.clone(),
            host_id,
            image_id,
            entry_id,
            virtual_disk_id: identity,
            volume_guid: guid,
            virtual_bytes: size,
        };
        disk.extent(&rec.volume_guid)?;
        empty(&path)?;
        native::mount(&path, &rec.volume_guid)?;
        completed.push("mount");
        stage = "verify";
        rec.verify(&disk)?;
        drop(dir);
        drop(disk);
        stage = "register";
        write_record(reg.last(), &rec)?;
        completed.push("register");
        if auto_mount {
            stage = "automount";
            let exe = std::env::current_exe()?;
            automount::register_for_record(&rec, &reg_path, &exe)?;
            completed.push("automount");
        }
        stage = "reopen";
        rec.info()
    })();
    result.map_err(|mut e|{
 if e.code!="INVALID_ARGUMENT"{e.stage=stage}
 e.data=Some(Box::new(serde_json::json!({"volumeId":key,"stage":stage,"completed":completed,"image":image,"mount":path})));e
 })
}
pub fn mount(id: &str) -> Result<Volume> {
    mount_in(id, registry()?)
}
pub fn mount_in(id: &str, home: impl AsRef<Path>) -> Result<Volume> {
    let reg_path = local(home.as_ref())?;
    let rec = read_record_in(id, &reg_path)?;
    let mut completed = vec![];
    let mut stage = "preflight";
    let result = (|| -> Result<Volume> {
        admin()?;
        let (host, disk) = rec.check(true)?;
        let dir = entry(host.last())?;
        if is_link(&dir)? {
            rec.verify(&disk)?;
            drop(disk);
            return rec.info();
        }
        empty(&rec.path())?;
        match disk.number() {
            Err(e) if matches!(e.os_code, Some(2 | 55 | 1167 | 1168)) => {
                stage = "attach";
                disk.attach()?;
                completed.push("attach");
            }
            Err(e) => return Err(e),
            Ok(_) => (),
        }
        stage = "verify";
        wait(|| disk.extent(&rec.volume_guid))?;
        if !describe(&rec.volume_guid)?.can_clone() || disk.identity()? != rec.virtual_disk_id {
            return Err(unsafe_path("重挂前能力或身份不匹配"));
        }
        empty(&rec.path())?;
        stage = "mount";
        native::mount(&rec.path(), &rec.volume_guid)?;
        completed.push("mount");
        stage = "verify";
        rec.verify(&disk)?;
        drop(dir);
        drop(disk);
        rec.info()
    })();
    result.map_err(|mut e|{
        e.stage=stage;
        let detail=serde_json::json!({"stage":stage,"completed":completed,"volumeId":id,"image":rec.image(),"mount":rec.path()});
        e.data=Some(Box::new(detail));e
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
        if path.extension().is_some_and(|ext| ext == "json") {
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
