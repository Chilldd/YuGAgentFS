use std::{
    fs,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{BSTR, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::*,
        Storage::{FileSystem::*, Vhd::*},
        System::{
            Com::*, Ioctl::VOLUME_DISK_EXTENTS, Variant::VARIANT, Wmi::*, IO::DeviceIoControl,
        },
    },
};
#[allow(dead_code)]
mod probe {
    include!("../probe.rs");
    pub fn clone_test(a: &Path, b: &Path) -> io::Result<u64> {
        one(a, b, false, Path::new("cancel"))
    }
}
type Obj = IWbemClassObject;
const SIZE: u64 = 52 << 30;
fn wide(s: &[u16]) -> String {
    String::from_utf16(&s[..s.iter().position(|x| *x == 0).unwrap()]).unwrap()
}
unsafe fn get(o: &Obj, k: &str) -> VARIANT {
    let mut v = VARIANT::default();
    o.Get(&HSTRING::from(k), 0, &mut v, None, None).unwrap();
    v
}
unsafe fn prop(o: &Obj, k: &str) -> String {
    BSTR::try_from(&get(o, k)).unwrap().to_string()
}
unsafe fn query(s: &IWbemServices, q: &str) -> Obj {
    for _ in 0..30 {
        let it = s
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(q),
                WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .unwrap();
        let mut a = [None, None];
        let mut n = 0;
        it.Next(5000, &mut a, &mut n).ok().unwrap();
        if n > 0 {
            assert_eq!(n, 1);
            return a[0].take().unwrap();
        }
        thread::sleep(Duration::from_millis(300));
    }
    panic!("missing {q}")
}
unsafe fn call(s: &IWbemServices, o: &Obj, method: &str, args: &[(&str, VARIANT)]) {
    let t = Instant::now();
    let mut cls = None;
    s.GetObject(
        &BSTR::from(prop(o, "__CLASS")),
        Default::default(),
        None,
        Some(&mut cls),
        None,
    )
    .unwrap();
    let mut sig = None;
    cls.unwrap()
        .GetMethod(&HSTRING::from(method), 0, &mut sig, std::ptr::null_mut())
        .unwrap();
    let input = sig.unwrap().SpawnInstance(0).unwrap();
    for (name, v) in args {
        input.Put(&HSTRING::from(*name), 0, v, 0).unwrap();
    }
    let mut output = None;
    s.ExecMethod(
        &BSTR::from(prop(o, "__PATH")),
        &BSTR::from(method),
        Default::default(),
        None,
        &input,
        Some(&mut output),
        None,
    )
    .unwrap();
    let rc = u32::try_from(&get(&output.unwrap(), "ReturnValue")).unwrap();
    println!("{method} rc={rc} time={:?}", t.elapsed());
    assert_eq!(rc, 0);
}
unsafe fn number(h: HANDLE) -> u32 {
    let mut buf = [0u16; 256];
    let mut n = 512;
    GetVirtualDiskPhysicalPath(h, &mut n, PWSTR(buf.as_mut_ptr()))
        .ok()
        .unwrap();
    wide(&buf)
        .to_ascii_lowercase()
        .strip_prefix(r"\\.\physicaldrive")
        .unwrap()
        .parse()
        .unwrap()
}
unsafe fn disk(s: &IWbemServices, h: HANDLE, id: u32, style: &str) -> Obj {
    assert_eq!(number(h), id);
    let obj = query(s, &format!("SELECT * FROM MSFT_Disk WHERE Number={id}"));
    for (k, v) in [
        ("BusType", "15"),
        ("Size", &SIZE.to_string()),
        ("PartitionStyle", style),
    ] {
        let got = prop(&obj, k);
        println!("{k}={got}");
        assert_eq!(got, v);
    }
    assert_eq!(number(h), id);
    obj
}
unsafe fn extent(vol: &str, id: u32) {
    assert!(vol.starts_with(r"\\?\Volume{") && vol.ends_with("}\\"));
    let f = fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(7)
        .open(vol.trim_end_matches('\\'))
        .unwrap();
    let mut ex = VOLUME_DISK_EXTENTS::default();
    let mut n = 0;
    DeviceIoControl(
        HANDLE(f.as_raw_handle()),
        0x560000,
        None,
        0,
        Some((&mut ex as *mut VOLUME_DISK_EXTENTS).cast()),
        size_of_val(&ex) as _,
        Some(&mut n),
        None,
    )
    .unwrap();
    assert_eq!(ex.NumberOfDiskExtents, 1);
    assert_eq!(ex.Extents[0].DiskNumber, id);
}
unsafe fn prepare(h: HANDLE) -> String {
    CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
    CoInitializeSecurity(
        None,
        -1,
        None,
        None,
        RPC_C_AUTHN_LEVEL_DEFAULT,
        RPC_C_IMP_LEVEL_IMPERSONATE,
        None,
        EOAC_NONE,
        None,
    )
    .unwrap();
    let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).unwrap();
    let e = BSTR::new();
    let s = loc
        .ConnectServer(
            &BSTR::from(r"ROOT\Microsoft\Windows\Storage"),
            &e,
            &e,
            &e,
            0,
            &e,
            None,
        )
        .unwrap();
    CoSetProxyBlanket(
        &s,
        10,
        0,
        PCWSTR::null(),
        RPC_C_AUTHN_LEVEL_CALL,
        RPC_C_IMP_LEVEL_IMPERSONATE,
        None,
        EOAC_NONE,
    )
    .unwrap();
    let id = number(h);
    println!("physical={id}");
    let raw = disk(&s, h, id, "0");
    assert_eq!(prop(&raw, "NumberOfPartitions"), "0");
    call(&s, &raw, "Initialize", &[("PartitionStyle", 2i32.into())]);
    let gpt = disk(&s, h, id, "2");
    call(
        &s,
        &gpt,
        "CreatePartition",
        &[
            ("UseMaximumSize", true.into()),
            ("AssignDriveLetter", false.into()),
        ],
    );
    let part = query(
        &s,
        &format!("SELECT * FROM MSFT_Partition WHERE DiskNumber={id} AND Size > 1073741824"),
    );
    let v = query(
        &s,
        &format!(
            "ASSOCIATORS OF {{{}}} WHERE AssocClass=MSFT_PartitionToVolume",
            prop(&part, "__RELPATH")
        ),
    );
    let vol = prop(&v, "Path");
    println!("new volume {vol}");
    assert_eq!(number(h), id);
    extent(&vol, id);
    call(
        &s,
        &v,
        "Format",
        &[
            ("FileSystem", BSTR::from("ReFS").into()),
            ("FileSystemLabel", BSTR::from("YuG-Lab").into()),
            ("DevDrive", true.into()),
            ("Full", false.into()),
            ("AllocationUnitSize", 4096i32.into()),
        ],
    );
    vol
}
// 异常时保留已附加的测试卷供核查，不在析构中强制分离。
struct Disk(HANDLE);
impl Drop for Disk {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
unsafe fn attach(d: &Disk) {
    let flags =
        ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER | ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME;
    AttachVirtualDisk(d.0, None, flags, 0, None, None)
        .ok()
        .unwrap();
}
unsafe fn guid(path: &str) -> String {
    let mut b = [0; 128];
    GetVolumeNameForVolumeMountPointW(&HSTRING::from(path), &mut b).unwrap();
    wide(&b)
}
unsafe fn mount(d: &mut Disk, vol: &str, path: &str) {
    extent(vol, number(d.0));
    SetVolumeMountPointW(&HSTRING::from(path), &HSTRING::from(vol)).unwrap();

    assert_eq!(guid(path), vol);
}
unsafe fn verify(path: &str, vol: &str) {
    assert_eq!(guid(path), vol);
    let mut b = [0; 64];
    let (mut flags, mut spc, mut bps) = (0, 0, 0);
    GetVolumeInformationW(
        &HSTRING::from(path),
        None,
        None,
        None,
        Some(&mut flags),
        Some(&mut b),
    )
    .unwrap();
    GetDiskFreeSpaceW(
        &HSTRING::from(path),
        Some(&mut spc),
        Some(&mut bps),
        None,
        None,
    )
    .unwrap();
    println!("fs={} flags={flags:x} cluster={}", wide(&b), spc * bps);
    assert_eq!(wide(&b), "ReFS");
    assert_ne!(flags & 0x08000000, 0);
    assert_eq!(spc * bps, 4096);
    let root = Path::new(path);
    let a = root.join("seed.bin");
    let b = root.join("clone.bin");
    let bytes: Vec<_> = (0..1048609).map(|i| (i % 251) as u8).collect();
    fs::write(&a, &bytes).unwrap();
    let written = probe::clone_test(&a, &b).unwrap();
    assert_eq!(written, 33);
    assert_eq!(fs::read(&b).unwrap(), bytes);
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .open(&b)
        .unwrap()
        .write_all(b"edit")
        .unwrap();
    assert_eq!(fs::read(&a).unwrap(), bytes);
    fs::remove_file(&b).unwrap();
    assert_eq!(fs::read(&a).unwrap(), bytes);
    println!("clone=1048576 tail=33 compare/write/delete OK");
}
unsafe fn check_paths(vol: &str, path: &str) {
    let mut buf = [0u16; 2048];
    let mut n = 0;
    GetVolumePathNamesForVolumeNameW(&HSTRING::from(vol), Some(&mut buf), &mut n).unwrap();
    let paths: Vec<_> = buf
        .split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(wide_nonempty)
        .collect();
    println!("mounts={paths:?}");
    assert_eq!(paths, [path]);
}
fn wide_nonempty(s: &[u16]) -> String {
    String::from_utf16(s).unwrap()
}
unsafe fn identity(h: HANDLE) -> String {
    let mut info = GET_VIRTUAL_DISK_INFO::default();
    info.Version = GET_VIRTUAL_DISK_INFO_IDENTIFIER;
    let mut size = size_of_val(&info) as u32;
    GetVirtualDiskInformation(h, &mut size, &mut info, None)
        .ok()
        .unwrap();
    println!("Identifier={:?}", info.Anonymous.Identifier);
    info.Version = GET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID;
    let mut n = size_of_val(&info) as u32;
    GetVirtualDiskInformation(h, &mut n, &mut info, None)
        .ok()
        .unwrap();
    format!("{:?}", info.Anonymous.VirtualDiskId)
}
unsafe fn close_volume(d: &mut Disk, vol: &str, path: &str) {
    assert_eq!(guid(path), vol);
    extent(vol, number(d.0));
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(3)
        .open(vol.trim_end_matches('\\'))
        .unwrap();
    let handle = HANDLE(f.as_raw_handle());
    f.sync_all().unwrap();
    let mut n = 0;
    for i in 0..40 {
        match DeviceIoControl(
            handle,
            windows::Win32::System::Ioctl::FSCTL_LOCK_VOLUME,
            None,
            0,
            None,
            0,
            Some(&mut n),
            None,
        ) {
            Ok(()) => break,
            Err(e) if i == 39 => panic!("lock failed {e}"),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    DeviceIoControl(
        handle,
        windows::Win32::System::Ioctl::FSCTL_DISMOUNT_VOLUME,
        None,
        0,
        None,
        0,
        Some(&mut n),
        None,
    )
    .unwrap();
    DeleteVolumeMountPointW(&HSTRING::from(path)).unwrap();

    drop(f);
    DetachVirtualDisk(d.0, DETACH_VIRTUAL_DISK_FLAG_NONE, 0)
        .ok()
        .unwrap();

    println!("flush lock dismount unmount detach OK");
}
fn main() {
    unsafe {
        let root = std::env::current_dir().unwrap();
        let file = root.join("test.vhdx");
        let mp = root.join("mount");
        let path = format!("{}\\", mp.display());
        let ty = VIRTUAL_STORAGE_TYPE {
            DeviceId: 3,
            VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
        };
        let name = HSTRING::from(file.as_os_str());
        let mut h = HANDLE::default();
        if std::env::args().nth(1).as_deref() == Some("resume") {
            let receipt = fs::read_to_string("receipt.txt").unwrap();
            let (id, vol) = receipt.split_once('\n').unwrap();
            let mut op = OPEN_VIRTUAL_DISK_PARAMETERS::default();
            op.Version = OPEN_VIRTUAL_DISK_VERSION_1;
            OpenVirtualDisk(
                &ty,
                &name,
                VIRTUAL_DISK_ACCESS_ALL,
                OPEN_VIRTUAL_DISK_FLAG_NONE,
                Some(&op),
                &mut h,
            )
            .ok()
            .unwrap();
            assert_eq!(identity(h), id);
            assert_eq!(guid(&path), vol);
            extent(vol, number(h));
            let mut d = Disk(h);
            let expected: Vec<_> = (0..1048609).map(|i| (i % 251) as u8).collect();
            assert!(fs::read(mp.join("seed.bin")).unwrap() == expected);
            println!(
                "after creator exit pid={} id={id} content OK",
                std::process::id()
            );
            check_paths(vol, &path);
            let busy = fs::File::open(mp.join("seed.bin")).unwrap();
            let vf = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(3)
                .open(vol.trim_end_matches('\\'))
                .unwrap();
            let mut n = 0;
            let err = DeviceIoControl(
                HANDLE(vf.as_raw_handle()),
                windows::Win32::System::Ioctl::FSCTL_LOCK_VOLUME,
                None,
                0,
                None,
                0,
                Some(&mut n),
                None,
            )
            .unwrap_err();
            println!("open file blocks volume lock: {err:?}");
            drop(vf);
            drop(busy);
            for i in 1..=3 {
                let marker = vec![i; 65539];
                fs::write(mp.join("latest.bin"), &marker).unwrap();
                close_volume(&mut d, vol, &path);
                assert!(mp.read_dir().unwrap().next().is_none());
                println!("unmounted: host directory empty");
                thread::sleep(Duration::from_millis(600));
                attach(&d);
                thread::sleep(Duration::from_millis(900));
                assert_eq!(identity(h), id);
                mount(&mut d, vol, &path);
                check_paths(vol, &path);
                assert!(fs::read(mp.join("seed.bin")).unwrap() == expected);
                assert!(fs::read(mp.join("latest.bin")).unwrap() == marker);
                println!("reattached content OK {i}");
            }
            close_volume(&mut d, vol, &path);
            drop(d);
            assert!(mp.read_dir().unwrap().next().is_none());
            println!("host length={}", file.metadata().unwrap().len());
            return;
        }
        fs::create_dir(&mp).unwrap();
        assert!(!file.try_exists().unwrap());
        let mut p = CREATE_VIRTUAL_DISK_PARAMETERS::default();
        p.Version = CREATE_VIRTUAL_DISK_VERSION_1;
        p.Anonymous.Version1 = CREATE_VIRTUAL_DISK_PARAMETERS_0_0 {
            MaximumSize: SIZE,
            ..Default::default()
        };
        CreateVirtualDisk(
            &ty,
            &name,
            VIRTUAL_DISK_ACCESS_ALL,
            None,
            CREATE_VIRTUAL_DISK_FLAG_NONE,
            0,
            &p,
            None,
            &mut h,
        )
        .ok()
        .unwrap();
        let mut d = Disk(h);
        println!(
            "created {} bytes={}",
            file.display(),
            file.metadata().unwrap().len()
        );
        attach(&d);
        let id = identity(h);
        println!("creator pid={} id={id}", std::process::id());
        let vol = prepare(h);
        mount(&mut d, &vol, &path);
        verify(&path, &vol);
        check_paths(&vol, &path);
        assert_eq!(identity(h), id);
        assert!(fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&file)
            .is_err());
        println!("existing image not overwritten");
        fs::write("receipt.txt", format!("{id}\n{vol}")).unwrap();

        drop(d);
    }
}
