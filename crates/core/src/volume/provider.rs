//! 只有新建流程持有的 Disk 能进入这里。查询可以等待，写入方法绝不重试。
use super::{native::Disk, wait};
use crate::{Error, Result, unsafe_path};
use windows::{
    Win32::System::{Com::*, Variant::VARIANT, Wmi::*},
    core::{BSTR, HSTRING, PCWSTR},
};
type Object = IWbemClassObject;
fn missing() -> Error {
    Error::new("VOLUME_NOT_READY", "enumerate", "存储提供程序尚未返回对象")
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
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
fn number(o: &Object, k: &str) -> Result<u64> {
    prop(o, k)?
        .parse()
        .map_err(|_| unsafe_path("磁盘属性不是有效数字"))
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
    fn query(&self, q: &str) -> Result<Vec<Object>> {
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
                if result.len() > 2 {
                    return Err(unsafe_path("磁盘对象不唯一"));
                }
            }
            Ok(result)
        }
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
}
pub fn prepare(
    d: &Disk,
    size: u64,
    identity: &str,
    stage: &mut &'static str,
    completed: &mut Vec<&'static str>,
) -> Result<String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? }
    let _apt = Apartment;
    let svc = Provider::connect()?;
    let n = wait(|| d.number())?;
    let verify = || -> Result<()> {
        if d.identity()? != identity || d.number()? != n {
            return Err(unsafe_path("新建虚拟磁盘身份已变化"));
        }
        Ok(())
    };
    let disk = |style: u64| -> Result<Object> {
        verify()?;
        let obj = svc.one(&format!("SELECT * FROM MSFT_Disk WHERE Number={n}"))?;
        if number(&obj, "Number")? != u64::from(n)
            || number(&obj, "BusType")? != 15
            || number(&obj, "Size")? != size
            || number(&obj, "PartitionStyle")? != style
        {
            return Err(unsafe_path("新磁盘总线、容量、分区表或盘号不符"));
        }
        verify()?;
        Ok(obj)
    };
    *stage = "initialize";
    let raw = disk(0)?;
    let q = format!("SELECT * FROM MSFT_Partition WHERE DiskNumber={n}");
    if number(&raw, "NumberOfPartitions")? != 0 || !svc.query(&q)?.is_empty() {
        return Err(unsafe_path("新磁盘必须为空白 RAW"));
    }
    verify()?;
    svc.invoke(&raw, "Initialize", &[("PartitionStyle", 2i32.into())])?;
    completed.push("initialize");
    *stage = "partition";
    let gpt = disk(2)?;
    let reserved = |o: &Object| -> Result<bool> {
        Ok(prop(o, "GptType")?
            .trim_matches(['{', '}'])
            .eq_ignore_ascii_case("E3C9E316-0B5C-4DB8-817D-F92DF00215AE"))
    };
    let initial = svc.query(&q)?;
    if initial.len() > 1
        || initial
            .first()
            .is_some_and(|o| !reserved(o).unwrap_or(false))
    {
        return Err(unsafe_path("GPT 初始化后出现非预期分区"));
    }
    verify()?;
    svc.invoke(
        &gpt,
        "CreatePartition",
        &[
            ("UseMaximumSize", true.into()),
            ("AssignDriveLetter", false.into()),
        ],
    )?;
    completed.push("partition");
    *stage = "verifyPartition";
    let part = wait(|| {
        let mut data = None;
        for obj in svc.query(&q)? {
            if reserved(&obj)? {
                continue;
            }
            if data.is_some()
                || !prop(&obj, "GptType")?
                    .trim_matches(['{', '}'])
                    .eq_ignore_ascii_case("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7")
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
    let expected = (number(&part, "Offset")?, number(&part, "Size")?);
    let fs = value(&volume, "FileSystem")?;
    let blank = unsafe { matches!(fs.Anonymous.Anonymous.vt.0, 0 | 1) }
        || matches!(
            BSTR::try_from(&fs)?.to_string().as_str(),
            "" | "RAW" | "Unknown"
        );
    if !blank || expected.1 < size / 2 || d.extent(&guid)? != expected {
        return Err(unsafe_path("新卷不是空白卷或区段不一致"));
    }
    disk(2)?;
    verify()?;
    *stage = "format";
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
    completed.push("format");
    verify()?;
    Ok(guid)
}
