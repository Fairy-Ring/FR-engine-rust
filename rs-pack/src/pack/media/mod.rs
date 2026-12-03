#[cfg(before_530)]
use crate::archive::JagArchive;
#[cfg(since_530)]
use crate::archive::{self, ArchiveVersions};
#[cfg(since_530)]
use crate::cache::js5::PackedCache;
#[cfg(since_530)]
use crate::pack::incremental::Stage;
#[cfg(since_530)]
use crate::pack::js5::{PreparedGroup, insert_archive, load_name_hashes, versions_dep};
#[cfg(since_530)]
use crate::pack::names::{AssetNames, archive_name};
#[cfg(since_530)]
use crate::{sheet, tga};
use anyhow::{Context, Result, bail, ensure};
#[cfg(before_530)]
use rs_io::jag::JagFile;
#[cfg(since_530)]
use rs_io::js5::index::FileInfo;
use std::collections::HashMap;
use std::fs;
#[cfg(before_530)]
use std::io::Cursor;
use std::path::Path;
#[cfg(before_530)]
use std::path::PathBuf;
#[cfg(before_530)]
use tracing::debug;

#[cfg(before_530)]
pub(crate) fn encode_source_image(
    index: &mut Vec<u8>,
    source_dir: &Path,
    safe_name: &str,
) -> Result<Vec<u8>> {
    let image_path = source_dir.join(format!("{safe_name}.png"));
    let image =
        fs::read(&image_path).with_context(|| format!("reading {}", image_path.display()))?;
    let mut reader = png::Decoder::new(Cursor::new(image.as_slice()))
        .read_info()
        .with_context(|| format!("decoding {}", image_path.display()))?;
    let size = reader
        .output_buffer_size()
        .context("PNG output size overflow")?;
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels)?;
    pixels.truncate(info.buffer_size());
    ensure!(
        info.bit_depth == png::BitDepth::Eight,
        "Unsupported PNG bit depth {:?} in {}",
        info.bit_depth,
        image_path.display()
    );
    let (width, height) = (info.width as usize, info.height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::Rgb => {
            let mut rgba = Vec::with_capacity(width * height * 4);
            for rgb in pixels.chunks_exact(3) {
                rgba.extend_from_slice(rgb);
                rgba.push(255);
            }
            rgba
        }
        other => bail!(
            "Unsupported PNG color type {other:?} in {}",
            image_path.display()
        ),
    };

    let metadata_path = source_dir.join("meta").join(format!("{safe_name}.opt"));
    let (tile_width, tile_height) = if metadata_path.is_file() {
        let metadata = fs::read_to_string(&metadata_path)
            .with_context(|| format!("reading {}", metadata_path.display()))?;
        let dimensions = metadata
            .lines()
            .next()
            .context("missing sprite dimensions")?
            .trim();
        let (width, height) = dimensions
            .split_once('x')
            .context("expected sprite dimensions as widthxheight")?;
        (width.parse::<usize>()?, height.parse::<usize>()?)
    } else {
        (width, height)
    };
    ensure!(
        tile_width > 0 && tile_height > 0 && width % tile_width == 0 && height % tile_height == 0,
        "Invalid image metadata in {}",
        image_path.display()
    );

    let magenta = [255, 0, 255];
    let mut palette = vec![magenta];
    let mut palette_indices = HashMap::new();
    palette_indices.insert(magenta, 0u8);
    for pixel in rgba.chunks_exact(4) {
        let rgb = [pixel[0], pixel[1], pixel[2]];
        if let std::collections::hash_map::Entry::Vacant(entry) = palette_indices.entry(rgb) {
            ensure!(
                palette.len() < 255,
                "More than 255 sprite colours in {}",
                image_path.display()
            );
            let color_index = palette.len() as u8;
            palette.push(rgb);
            entry.insert(color_index);
        }
    }

    let mut data = Vec::new();
    let offset = index.len() as u16;
    data.extend_from_slice(&offset.to_be_bytes());
    index.extend_from_slice(&(tile_width as u16).to_be_bytes());
    index.extend_from_slice(&(tile_height as u16).to_be_bytes());
    index.push(palette.len() as u8);
    for color in palette.iter().skip(1) {
        index.extend_from_slice(color);
    }

    let columns = width / tile_width;
    let rows = height / tile_height;
    for y in 0..rows {
        for x in 0..columns {
            encode_source_frame(
                index,
                &mut data,
                &rgba,
                width,
                x * tile_width,
                y * tile_height,
                tile_width,
                tile_height,
                &palette_indices,
            );
        }
    }
    Ok(data)
}

#[cfg(before_530)]
fn encode_source_frame(
    index: &mut Vec<u8>,
    data: &mut Vec<u8>,
    pixels: &[u8],
    image_width: usize,
    origin_x: usize,
    origin_y: usize,
    tile_width: usize,
    tile_height: usize,
    palette_indices: &HashMap<[u8; 3], u8>,
) {
    let rgb_at = |x: usize, y: usize| {
        let offset = (y * image_width + x) * 4;
        [pixels[offset], pixels[offset + 1], pixels[offset + 2]]
    };
    let mut left = tile_width;
    let mut top = tile_height;
    let mut right = 0;
    let mut bottom = 0;
    let mut has_content = false;
    for y in 0..tile_height {
        for x in 0..tile_width {
            if rgb_at(origin_x + x, origin_y + y) != [255, 0, 255] {
                has_content = true;
                left = left.min(x);
                top = top.min(y);
                right = right.max(x);
                bottom = bottom.max(y);
            }
        }
    }
    let (crop_x, crop_y, width, height) = if has_content {
        (left, top, right - left + 1, bottom - top + 1)
    } else {
        (0, 0, tile_width, tile_height)
    };

    let mut row_transitions = 0;
    let mut column_transitions = 0;
    let mut previous_row = None;
    let mut previous_column = None;
    for i in 0..width * height {
        let row = rgb_at(origin_x + crop_x + i % width, origin_y + crop_y + i / width);
        let column = rgb_at(
            origin_x + crop_x + i / height,
            origin_y + crop_y + i % height,
        );
        if let Some(previous) = previous_row {
            row_transitions += usize::from(row != previous);
            column_transitions += usize::from(column != previous_column.unwrap());
        }
        previous_row = Some(row);
        previous_column = Some(column);
    }
    let pixel_order = u8::from(column_transitions < row_transitions);
    index.push(crop_x as u8);
    index.push(crop_y as u8);
    index.extend_from_slice(&(width as u16).to_be_bytes());
    index.extend_from_slice(&(height as u16).to_be_bytes());
    index.push(pixel_order);

    if pixel_order == 1 {
        for x in 0..width {
            for y in 0..height {
                data.push(palette_indices[&rgb_at(origin_x + crop_x + x, origin_y + crop_y + y)]);
            }
        }
    } else {
        for y in 0..height {
            for x in 0..width {
                data.push(palette_indices[&rgb_at(origin_x + crop_x + x, origin_y + crop_y + y)]);
            }
        }
    }
}

#[cfg(before_530)]
fn collect_pngs(directory: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            collect_pngs(&path, out)?;
        } else if path.extension().is_some_and(|extension| extension == "png") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(before_530)]
pub fn pack_media_jag(content_dir: &Path) -> Vec<u8> {
    let sprite_dir = content_dir.join("sprites");
    let mut sprites = Vec::new();
    collect_pngs(&sprite_dir, &mut sprites)
        .unwrap_or_else(|e| panic!("Could not enumerate sprites: {e:#}"));
    // Match the source packer's lexical file order, with sheets grouped last.
    sprites.sort_by(|a, b| {
        let has_metadata = |path: &Path| {
            let name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            sprite_dir.join("meta").join(format!("{name}.opt")).exists()
        };
        has_metadata(a)
            .cmp(&has_metadata(b))
            .then_with(|| a.file_name().cmp(&b.file_name()))
    });
    let sprite_count = sprites.len();
    let mut index = Vec::new();
    let mut groups = Vec::with_capacity(sprites.len());
    for path in sprites {
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_else(|| panic!("Invalid sprite filename: {}", path.display()))
            .to_owned();
        let data = encode_source_image(&mut index, &sprite_dir, &name)
            .unwrap_or_else(|e| panic!("Could not pack sprite {name}: {e:#}"));
        groups.push((name, data));
    }

    let mut jag = JagFile::new();
    jag.write("index.dat", index);
    for (name, data) in groups {
        jag.write(&format!("{name}.dat"), data);
    }
    debug!("Packed {sprite_count} sprites into media Jag");
    jag.build(JagArchive::Media.compression())
}
#[cfg(since_530)]
pub fn pack_archive(
    store: &mut PackedCache,
    content_dir: &Path,
    pack_dir: &Path,
    versions: &HashMap<u8, ArchiveVersions>,
    names: &AssetNames,
) -> Result<()> {
    for &(aid, dir_name) in &[
        (archive::SPRITES, "sprites"),
        #[cfg(since_647)]
        (archive::LOADING_SPRITES, "loading_sprites"),
        #[cfg(since_647)]
        (archive::LOADING_SPRITES_RAW, "loading_sprites_raw"),
    ] {
        let format = archive::archive_format(aid).unwrap();
        let files = names.files(
            &content_dir.join(dir_name),
            archive_name(aid),
            &["sprite", "jpg"],
        )?;
        let ids: Vec<_> = files.iter().map(|(id, _)| *id).collect();
        let hashes = load_name_hashes(pack_dir, aid, &ids);
        let stage = Stage::new(&format!("archive {aid}"), vec![versions_dep(versions, aid)]);
        let mut groups = stage.groups(
            names,
            &files,
            |path| {
                vec![
                    path.clone(),
                    path.with_extension("tga"),
                    path.with_extension("alpha.tga"),
                ]
            },
            |gid, path, _| {
                let data = encode_sprite_sheet(path).with_context(|| path.display().to_string())?;
                let mut group = PreparedGroup::new(aid, gid, &data, versions)?;
                group.files = vec![FileInfo {
                    id: 0,
                    name_hash: None,
                }];
                Ok(group)
            },
        )?;
        stage.finish(Vec::new());
        for group in &mut groups {
            group.name_hash = hashes.get(&group.id).copied().unwrap_or(-1);
        }
        insert_archive(store, aid, format, versions, groups, "from TGA sheets")?;
    }
    Ok(())
}

#[cfg(since_530)]
struct SpriteGroup {
    area_width: u16,
    area_height: u16,
    palette: Vec<u32>,
    raw_palette: Vec<u32>,
    sprites: Vec<SpriteFrame>,
}

#[cfg(since_530)]
struct SpriteFrame {
    width: u16,
    height: u16,
    left_padding: u16,
    top_padding: u16,
    has_alpha: bool,
    column_major: bool,
    indices: Vec<u8>,
    alphas: Option<Vec<u8>>,
}

#[cfg(since_530)]
pub fn encode_sprite_sheet(path: &Path) -> Result<Vec<u8>> {
    if path.extension().is_some_and(|e| e == "jpg") {
        return Ok(fs::read(path)?);
    }
    let text = fs::read_to_string(path)?;
    let mut width = 0u16;
    let mut height = 0u16;
    let mut frames = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#') && !s.starts_with("//"))
    {
        let (key, value) = line.split_once('=').context("Expected sprite key=value")?;
        match key.trim() {
            "width" => width = value.trim().parse()?,
            "height" => height = value.trim().parse()?,
            "frame" => {
                let v: Vec<_> = value.split(',').map(str::trim).collect();
                ensure!(
                    v.len() == 6,
                    "Expected frame=x,y,width,height,rows|columns,opaque|alpha"
                );
                ensure!(
                    matches!(v[4], "rows" | "columns") && matches!(v[5], "opaque" | "alpha"),
                    "Invalid sprite flags"
                );
                frames.push(SpriteFrame {
                    left_padding: v[0].parse()?,
                    top_padding: v[1].parse()?,
                    width: v[2].parse()?,
                    height: v[3].parse()?,
                    column_major: v[4] == "columns",
                    has_alpha: v[5] == "alpha",
                    indices: Vec::new(),
                    alphas: None,
                });
            }
            _ => bail!("Unknown sprite property: {key}"),
        }
    }
    ensure!(
        width > 0 && height > 0 && !frames.is_empty() && frames.len() <= u16::MAX as usize,
        "Invalid sprite dimensions"
    );
    let image = tga::read(&path.with_extension("tga"));
    let alpha = frames
        .iter()
        .any(|f| f.has_alpha)
        .then(|| tga::read(&path.with_extension("alpha.tga")));
    let (cols, rows) = sheet::grid(width as usize, height as usize, frames.len());
    ensure!(
        image.width == cols * width as usize && image.height == rows * height as usize,
        "Sprite sheet dimensions do not match metadata"
    );
    ensure!(
        (1..=256).contains(&(image.palette.len() / 3)),
        "Sprite palette exceeds 256 colours"
    );
    if let Some(alpha) = &alpha {
        ensure!(
            alpha.width == image.width && alpha.height == image.height,
            "Alpha sheet size mismatch"
        );
    }
    for (i, frame) in frames.iter_mut().enumerate() {
        ensure!(
            frame.left_padding as usize + frame.width as usize <= width as usize
                && frame.top_padding as usize + frame.height as usize <= height as usize,
            "Sprite crop outside canvas"
        );
        let ox = i % cols * width as usize + frame.left_padding as usize;
        let oy = i / cols * height as usize + frame.top_padding as usize;
        let mut alphas = Vec::new();
        for y in 0..frame.height as usize {
            let start = (oy + y) * image.width + ox;
            frame
                .indices
                .extend_from_slice(&image.pixels[start..start + frame.width as usize]);
            if frame.has_alpha {
                let alpha = alpha.as_ref().unwrap();
                for index in &alpha.pixels[start..start + frame.width as usize] {
                    alphas.push(alpha.palette[*index as usize * 3]);
                }
            }
        }
        ensure!(
            frame
                .indices
                .iter()
                .all(|&i| i as usize * 3 < image.palette.len()),
            "Sprite palette index out of range"
        );
        frame.alphas = frame.has_alpha.then_some(alphas);
    }
    let palette: Vec<u32> = image
        .palette
        .as_chunks::<3>()
        .0
        .iter()
        .map(|c| (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32)
        .collect();
    Ok(encode_sprite_group_binary(&SpriteGroup {
        area_width: width,
        area_height: height,
        raw_palette: palette.clone(),
        palette,
        sprites: frames,
    }))
}

#[cfg(since_530)]
fn encode_sprite_group_binary(group: &SpriteGroup) -> Vec<u8> {
    let sprite_count = group.sprites.len();
    let palette = &group.palette;

    let mut pixel_data = Vec::new();
    for sprite in &group.sprites {
        let w = sprite.width as usize;
        let h = sprite.height as usize;
        let pixel_count = w * h;
        let mut flags: u8 = 0;
        if sprite.column_major {
            flags |= 0x01;
        }
        if sprite.has_alpha {
            flags |= 0x02;
        }
        pixel_data.push(flags);

        if sprite.has_alpha {
            let opaque_fallback = vec![0xFFu8; pixel_count];
            let alpha = sprite.alphas.as_deref().unwrap_or(&opaque_fallback);
            if !sprite.column_major {
                pixel_data.extend_from_slice(&sprite.indices[..pixel_count]);
                pixel_data.extend_from_slice(&alpha[..pixel_count]);
            } else {
                for x in 0..w {
                    for y in 0..h {
                        pixel_data.push(sprite.indices[x + y * w]);
                    }
                }
                for x in 0..w {
                    for y in 0..h {
                        pixel_data.push(alpha[x + y * w]);
                    }
                }
            }
        } else if !sprite.column_major {
            pixel_data.extend_from_slice(&sprite.indices[..pixel_count]);
        } else {
            for x in 0..w {
                for y in 0..h {
                    pixel_data.push(sprite.indices[x + y * w]);
                }
            }
        }
    }

    let binary_palette = &group.raw_palette;
    let mut palette_data = Vec::new();
    for &rgb in binary_palette.iter().skip(1) {
        palette_data.push(((rgb >> 16) & 0xFF) as u8);
        palette_data.push(((rgb >> 8) & 0xFF) as u8);
        palette_data.push((rgb & 0xFF) as u8);
    }

    let mut meta = Vec::new();
    meta.extend_from_slice(&group.area_width.to_be_bytes());
    meta.extend_from_slice(&group.area_height.to_be_bytes());
    meta.push((palette.len() - 1) as u8);
    for s in &group.sprites {
        meta.extend_from_slice(&s.left_padding.to_be_bytes());
    }
    for s in &group.sprites {
        meta.extend_from_slice(&s.top_padding.to_be_bytes());
    }
    for s in &group.sprites {
        meta.extend_from_slice(&s.width.to_be_bytes());
    }
    for s in &group.sprites {
        meta.extend_from_slice(&s.height.to_be_bytes());
    }

    let mut out = Vec::with_capacity(pixel_data.len() + palette_data.len() + meta.len() + 2);
    out.extend_from_slice(&pixel_data);
    out.extend_from_slice(&palette_data);
    out.extend_from_slice(&meta);
    out.extend_from_slice(&(sprite_count as u16).to_be_bytes());
    out
}
