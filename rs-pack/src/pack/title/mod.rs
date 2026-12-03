#[cfg(before_530)]
use crate::archive::JagArchive;
use crate::pack::media::encode_source_image;
use rs_io::jag::JagFile;
use std::fs;
use std::path::Path;
use tracing::debug;

pub fn pack_title_jag(content_dir: &Path) -> Vec<u8> {
    let title_dir = content_dir.join("title");
    let font_dir = content_dir.join("fonts");
    let mut index = Vec::new();
    let mut jag = JagFile::new();

    for (name, source_dir) in [
        ("p11_full", font_dir.as_path()),
        ("p12_full", font_dir.as_path()),
        ("b12_full", font_dir.as_path()),
        ("q8_full", font_dir.as_path()),
        ("logo", title_dir.as_path()),
    ] {
        let data = encode_source_image(&mut index, source_dir, name)
            .unwrap_or_else(|e| panic!("Could not pack title sprite {name}: {e:#}"));
        jag.write(&format!("{name}.dat"), data);
    }

    let title_jpg = fs::read(content_dir.join("binary").join("title.jpg"))
        .unwrap_or_else(|e| panic!("Could not read title.jpg: {e}"));
    jag.write("title.dat", title_jpg);

    for name in ["titlebox", "titlebutton", "runes"] {
        let data = encode_source_image(&mut index, &title_dir, name)
            .unwrap_or_else(|e| panic!("Could not pack title sprite {name}: {e:#}"));
        jag.write(&format!("{name}.dat"), data);
    }

    jag.write("index.dat", index);
    debug!("Packed title Jag (8 sprites + title.jpg)");
    jag.build(JagArchive::Title.compression())
}
