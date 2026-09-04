fn main() {
    ensure_icon();
    tauri_build::build()
}

fn ensure_icon() {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("icons");
    let path = directory.join("icon.ico");
    if path.exists() {
        return;
    }
    std::fs::create_dir_all(directory).expect("create icons directory");

    let mut icon = Vec::with_capacity(4286);
    icon.extend_from_slice(&0u16.to_le_bytes());
    icon.extend_from_slice(&1u16.to_le_bytes());
    icon.extend_from_slice(&1u16.to_le_bytes());
    icon.extend_from_slice(&[32, 32, 0, 0]);
    icon.extend_from_slice(&1u16.to_le_bytes());
    icon.extend_from_slice(&32u16.to_le_bytes());
    icon.extend_from_slice(&4264u32.to_le_bytes());
    icon.extend_from_slice(&22u32.to_le_bytes());
    icon.extend_from_slice(&40u32.to_le_bytes());
    icon.extend_from_slice(&32i32.to_le_bytes());
    icon.extend_from_slice(&64i32.to_le_bytes());
    icon.extend_from_slice(&1u16.to_le_bytes());
    icon.extend_from_slice(&32u16.to_le_bytes());
    icon.extend_from_slice(&0u32.to_le_bytes());
    icon.extend_from_slice(&4096u32.to_le_bytes());
    icon.extend_from_slice(&[0; 16]);

    for row in 0..32 {
        let y = 31 - row;
        for x in 0..32 {
            let arrow = (7..=22).contains(&x) && (14..=17).contains(&y)
                || (18..=24).contains(&x) && (y - 16_i32).abs() <= x - 18;
            let (red, green, blue) = if arrow { (255, 120, 73) } else { (15, 26, 32) };
            icon.extend_from_slice(&[blue, green, red, 255]);
        }
    }
    icon.extend_from_slice(&[0; 128]);
    std::fs::write(path, icon).expect("write generated icon");
}
