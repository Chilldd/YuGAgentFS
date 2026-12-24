use std::path::Path;
fn main() {
    let a: Vec<_> = std::env::args().collect();
    if a.len() != 6
        || !matches!(a[1].as_str(), "rw" | "cow")
        || !matches!(a[4].as_str(), "1" | "4" | "8" | "16")
    {
        std::process::exit(2)
    }
    match probe::trial(
        Path::new(&a[2]),
        Path::new(&a[3]),
        a[4].parse().unwrap(),
        a[1] == "rw",
        Path::new(&a[5]),
    ) {
        Ok((n, b)) => println!(r#"{{"schema":1,"files":{n},"written":{b}}}"#),
        Err(e) => {
            let code = if e.kind() == std::io::ErrorKind::Interrupted {
                130
            } else {
                1
            };
            eprintln!("{e}");
            println!(
                r#"{{"schema":1,"exit":{code},"os":{}}}"#,
                e.raw_os_error().unwrap_or(0)
            );
            std::process::exit(code)
        }
    }
}
