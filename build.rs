fn main() {
    if std::env::var("TARGET")
        .unwrap()
        .contains("windows")
    {
        let mut res = winres::WindowsResource::new();

        res.set_icon("assets/app.ico");

        res.set("FileDescription", "Hwize");
        res.set("ProductName", "Hwize");
        res.set("InternalName", "Hwize");
        res.set("OriginalFilename", "Hwize.exe");

        res.compile().unwrap();
    }
}