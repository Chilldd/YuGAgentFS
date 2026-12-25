//! 存储提供程序封装：写入方法仅接受新建流程持有的虚拟磁盘，每次写入前均重新交叉核验
//! VirtualDiskId、盘号、BusType == 15 (Virtual)、容量、分区表与区段，绝不操作物理磁盘。
//! 查询可以等待，写入方法绝不重试。
use super::{
    native::Disk,
    ops::{AttachedDiskInfo, DiskPartitionInfo, PartitionCreated},
    wait,
};
use crate::{Error, Result, unsafe_path};
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        System::{Com::*, Variant::VARIANT, Wmi::*},
    },
    core::{BSTR, HSTRING, PCWSTR},
};

type Object = IWbemClassObject;

const BUS_TYPE_VIRTUAL: u64 = 15;
const PARTITION_STYLE_RAW: u64 = 0;
const PARTITION_STYLE_GPT: u64 = 2;
const GPT_TYPE_MSR: &str = "E3C9E316-0B5C-4DB8-817D-F92DF00215AE";
const GPT_TYPE_BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

fn missing() -> Error {
    Error::new("VOLUME_NOT_READY", "enumerate", "存储提供程序尚未返回对象")
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(windows::core::Error::from(hr).into())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() }
        }
    }
}

fn value(o: &Object, k: &str) -> Result<VARIANT> {
    let mut v = VARIANT::default();
    unsafe { o.Get(&HSTRING::from(k), 0, &mut v, None, None)? }
    Ok(v)
}

fn prop(o: &Object, k: &str) -> Result<String> {
    Ok(BSTR::try_from(&value(o, k)?)?.to_string())
}

fn opt_prop(o: &Object, k: &str) -> Option<String> {
    let v = value(o, k).ok()?;
    if unsafe { matches!(v.Anonymous.Anonymous.vt.0, 0 | 1) } {
        return None;
    }
    BSTR::try_from(&v).ok().map(|b| b.to_string())
}

fn number(o: &Object, k: &str) -> Result<u64> {
    prop(o, k)?
        .parse()
        .map_err(|_| unsafe_path("磁盘属性不是有效数字"))
}

fn is_msr_partition(o: &Object) -> Result<bool> {
    Ok(prop(o, "GptType")?
        .trim_matches(['{', '}'])
        .eq_ignore_ascii_case(GPT_TYPE_MSR))
}

fn is_blank_filesystem(volume: &Object) -> Result<bool> {
    let fs = value(volume, "FileSystem")?;
    let is_null_or_empty = unsafe { matches!(fs.Anonymous.Anonymous.vt.0, 0 | 1) };
    if is_null_or_empty {
        return Ok(true);
    }
    Ok(matches!(
        BSTR::try_from(&fs)?.to_string().as_str(),
        "" | "RAW" | "Unknown"
    ))
}

struct Provider(IWbemServices);

impl Provider {
    fn connect() -> Result<Self> {
        unsafe {
            let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
            let e = BSTR::new();
            let svc = loc.ConnectServer(
                &BSTR::from(r"ROOT\Microsoft\Windows\Storage"),
                &e,
                &e,
                &e,
                0,
                &e,
                None,
            )?;
            CoSetProxyBlanket(
                &svc,
                10,
                0,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )?;
            Ok(Self(svc))
        }
    }

    fn query_capped(&self, q: &str, max_items: usize) -> Result<Vec<Object>> {
        unsafe {
            let it = self.0.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(q),
                WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )?;
            let mut result = vec![];
            loop {
                let mut item = [None];
                let mut count = 0;
                let rc = it.Next(2000, &mut item, &mut count);
                rc.ok()?;
                if rc.0 == WBEM_S_TIMEDOUT.0 {
                    return Err(missing());
                }
                if count == 0 {
                    break;
                }
                result.push(item[0].take().ok_or_else(missing)?);
                if result.len() > max_items {
                    return Err(unsafe_path("磁盘对象数量超出预期"));
                }
            }
            Ok(result)
        }
    }

    fn query(&self, q: &str) -> Result<Vec<Object>> {
        self.query_capped(q, 2)
    }

    fn one(&self, q: &str) -> Result<Object> {
        wait(|| {
            let mut v = self.query(q)?;
            if v.len() > 1 {
                return Err(unsafe_path("磁盘映射不唯一"));
            }
            v.pop().ok_or_else(missing)
        })
    }

    fn invoke(&self, o: &Object, method: &str, args: &[(&str, VARIANT)]) -> Result<()> {
        unsafe {
            let mut class = None;
            self.0.GetObject(
                &BSTR::from(prop(o, "__CLASS")?),
                Default::default(),
                None,
                Some(&mut class),
                None,
            )?;
            let mut sig = None;
            class.ok_or_else(missing)?.GetMethod(
                &HSTRING::from(method),
                0,
                &mut sig,
                std::ptr::null_mut(),
            )?;
            let input = sig.ok_or_else(missing)?.SpawnInstance(0)?;
            for (k, v) in args {
                input.Put(&HSTRING::from(*k), 0, v, 0)?
            }
            let mut output = None;
            self.0.ExecMethod(
                &BSTR::from(prop(o, "__PATH")?),
                &BSTR::from(method),
                Default::default(),
                None,
                &input,
                Some(&mut output),
                None,
            )?;
            let code = u32::try_from(&value(&output.ok_or_else(missing)?, "ReturnValue")?)?;
            if code != 0 {
                return Err(Error {
                    os_code: Some(code as i32),
                    ..Error::new("VOLUME_ERROR", "provider", format!("{method} 返回 {code}"))
                });
            }
            Ok(())
        }
    }

    fn verify_virtual_disk(
        &self,
        d: &Disk,
        n: u32,
        size: u64,
        identity: &str,
        expected_style: u64,
    ) -> Result<Object> {
        verify_disk_handle(d, n, identity)?;
        let obj = self.one(&format!("SELECT * FROM MSFT_Disk WHERE Number={n}"))?;
        if number(&obj, "Number")? != u64::from(n)
            || number(&obj, "BusType")? != BUS_TYPE_VIRTUAL
            || number(&obj, "Size")? != size
            || number(&obj, "PartitionStyle")? != expected_style
        {
            return Err(unsafe_path("新磁盘总线、容量、分区表或盘号不符"));
        }
        verify_disk_handle(d, n, identity)?;
        Ok(obj)
    }
}

fn verify_disk_handle(d: &Disk, n: u32, identity: &str) -> Result<()> {
    if d.identity()? != identity || d.number()? != n {
        return Err(unsafe_path("新建虚拟磁盘身份或盘号已变化"));
    }
    Ok(())
}

/// 阶段 3：将已核验为空白 RAW 的虚拟磁盘初始化为 GPT。
pub fn initialize_gpt(d: &Disk, n: u32, size: u64, identity: &str) -> Result<()> {
    let _com = ComGuard::init()?;
    let svc = Provider::connect()?;
    let raw = svc.verify_virtual_disk(d, n, size, identity, PARTITION_STYLE_RAW)?;
    let q = format!("SELECT * FROM MSFT_Partition WHERE DiskNumber={n}");
    if number(&raw, "NumberOfPartitions")? != 0 || !svc.query(&q)?.is_empty() {
        return Err(unsafe_path("新磁盘必须为空白 RAW"));
    }
    verify_disk_handle(d, n, identity)?;
    svc.invoke(
        &raw,
        "Initialize",
        &[("PartitionStyle", (PARTITION_STYLE_GPT as i32).into())],
    )?;
    // 确认初始化后分区表已变为 GPT 且虚拟磁盘身份未变化
    let _ = svc.verify_virtual_disk(d, n, size, identity, PARTITION_STYLE_GPT)?;
    Ok(())
}

/// 阶段 4：在已初始化为 GPT 的虚拟磁盘上创建单个最大数据分区，并核验空白卷与磁盘区段。
pub fn create_partition(d: &Disk, n: u32, size: u64, identity: &str) -> Result<PartitionCreated> {
    let _com = ComGuard::init()?;
    let svc = Provider::connect()?;
    let gpt = svc.verify_virtual_disk(d, n, size, identity, PARTITION_STYLE_GPT)?;
    let q = format!("SELECT * FROM MSFT_Partition WHERE DiskNumber={n}");
    let initial = svc.query(&q)?;
    if initial.len() > 1
        || initial
            .first()
            .is_some_and(|o| !is_msr_partition(o).unwrap_or(false))
    {
        return Err(unsafe_path("GPT 初始化后出现非预期分区"));
    }
    verify_disk_handle(d, n, identity)?;
    svc.invoke(
        &gpt,
        "CreatePartition",
        &[
            ("UseMaximumSize", true.into()),
            ("AssignDriveLetter", false.into()),
        ],
    )?;
    let part = wait(|| {
        let mut data = None;
        for obj in svc.query(&q)? {
            if is_msr_partition(&obj)? {
                continue;
            }
            if data.is_some()
                || !prop(&obj, "GptType")?
                    .trim_matches(['{', '}'])
                    .eq_ignore_ascii_case(GPT_TYPE_BASIC_DATA)
            {
                return Err(unsafe_path("新建数据分区不唯一或类型异常"));
            }
            data = Some(obj);
        }
        data.ok_or_else(missing)
    })?;
    let volume = svc.one(&format!(
        "ASSOCIATORS OF {{{}}} WHERE AssocClass=MSFT_PartitionToVolume",
        prop(&part, "__RELPATH")?
    ))?;
    let guid = prop(&volume, "Path")?;
    let offset = number(&part, "Offset")?;
    let length = number(&part, "Size")?;
    if !is_blank_filesystem(&volume)? || length < size / 2 || d.extent(&guid)? != (offset, length) {
        return Err(unsafe_path("新卷不是空白卷或区段不一致"));
    }
    let _ = svc.verify_virtual_disk(d, n, size, identity, PARTITION_STYLE_GPT)?;
    Ok(PartitionCreated {
        volume_guid: guid,
        partition_offset: offset,
        partition_length: length,
    })
}

/// 阶段 5：再次完整核验虚拟磁盘、GPT 数据分区、空白卷及区段后，将其格式化为 ReFS Dev Drive。
pub fn format_refs(
    d: &Disk,
    n: u32,
    size: u64,
    identity: &str,
    volume_guid: &str,
    expected_extent: (u64, u64),
) -> Result<()> {
    let _com = ComGuard::init()?;
    let svc = Provider::connect()?;
    let _ = svc.verify_virtual_disk(d, n, size, identity, PARTITION_STYLE_GPT)?;
    let q = format!("SELECT * FROM MSFT_Partition WHERE DiskNumber={n}");
    let mut data = None;
    for obj in svc.query(&q)? {
        if is_msr_partition(&obj)? {
            continue;
        }
        if data.is_some()
            || !prop(&obj, "GptType")?
                .trim_matches(['{', '}'])
                .eq_ignore_ascii_case(GPT_TYPE_BASIC_DATA)
        {
            return Err(unsafe_path("格式化前数据分区不唯一或类型异常"));
        }
        data = Some(obj);
    }
    let part = data.ok_or_else(|| unsafe_path("格式化前未找到新建数据分区"))?;
    let actual_part_extent = (number(&part, "Offset")?, number(&part, "Size")?);
    if actual_part_extent != expected_extent {
        return Err(unsafe_path("格式化前分区区段与记录不一致"));
    }
    let volume = svc.one(&format!(
        "ASSOCIATORS OF {{{}}} WHERE AssocClass=MSFT_PartitionToVolume",
        prop(&part, "__RELPATH")?
    ))?;
    let actual_guid = prop(&volume, "Path")?;
    if !actual_guid.eq_ignore_ascii_case(volume_guid)
        || !is_blank_filesystem(&volume)?
        || d.extent(volume_guid)? != expected_extent
    {
        return Err(unsafe_path("格式化前卷 GUID、空白状态或磁盘区段不匹配"));
    }
    verify_disk_handle(d, n, identity)?;
    svc.invoke(
        &volume,
        "Format",
        &[
            ("FileSystem", BSTR::from("ReFS").into()),
            ("FileSystemLabel", BSTR::from("YuG").into()),
            ("DevDrive", true.into()),
            ("Full", false.into()),
            ("AllocationUnitSize", 4096i32.into()),
        ],
    )?;
    verify_disk_handle(d, n, identity)?;
    Ok(())
}

/// 只读探测已打开虚拟磁盘的附加状态、总线类型、分区表与分区列表（绝不调用任何写入方法）。
pub fn inspect_attached_disk(d: &Disk) -> Result<Option<AttachedDiskInfo>> {
    let disk_number = match d.number() {
        Ok(n) => n,
        Err(e) if matches!(e.os_code, Some(2 | 55 | 1167 | 1168)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let _com = ComGuard::init()?;
    let svc = Provider::connect()?;
    let obj = svc.one(&format!(
        "SELECT * FROM MSFT_Disk WHERE Number={disk_number}"
    ))?;
    let bus_type = number(&obj, "BusType")?;
    let size = number(&obj, "Size")?;
    let partition_style = number(&obj, "PartitionStyle")?;
    let mut partitions = Vec::new();
    let q = format!("SELECT * FROM MSFT_Partition WHERE DiskNumber={disk_number}");
    for part in svc.query_capped(&q, 64)? {
        let gpt_type = opt_prop(&part, "GptType").unwrap_or_default();
        let offset = number(&part, "Offset").unwrap_or(0);
        let length = number(&part, "Size").unwrap_or(0);
        let (volume_guid, file_system) = if let Ok(rel) = prop(&part, "__RELPATH") {
            let assoc = format!("ASSOCIATORS OF {{{rel}}} WHERE AssocClass=MSFT_PartitionToVolume");
            if let Ok(vols) = svc.query_capped(&assoc, 4)
                && let Some(vol) = vols.first()
            {
                (opt_prop(vol, "Path"), opt_prop(vol, "FileSystem"))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        partitions.push(DiskPartitionInfo {
            gpt_type,
            offset,
            length,
            volume_guid,
            file_system,
        });
    }
    Ok(Some(AttachedDiskInfo {
        disk_number,
        bus_type,
        size,
        partition_style,
        partitions,
    }))
}
