fn main() {
    slint_build::compile("ui/app.slint").expect("Slint UI compile failed");

    // Значок в exe (проводник, панель задач, ярлыки) и сведения о файле.
    // Значок генерирует assets/make_icon.py.
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "nibmym");
        res.set("FileDescription", "nibmym - Yandex Music client");
        res.compile().expect("не удалось вшить значок в exe");
    }
}
