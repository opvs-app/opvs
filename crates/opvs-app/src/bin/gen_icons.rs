use std::collections::VecDeque;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use image::imageops::{self, FilterType};
use image::{ImageFormat, Rgba, RgbaImage};

const ICO_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256];
const ALPHA_TRIM_THRESHOLD: u8 = 48;
const PADDING_RATIO: f32 = 0.0;

const APP_ICON_RES_ID: u16 = 100;

/// Стабильная таблица ID ресурсов в `assets/opvs_icons.dll` (синхронна с `win_assoc.rs` и `OPVS_Setup.iss`).
const PACK_ICON_IDS: &[(&str, u16)] = &[
    // Видео (101..=106)
    ("mkv", 101),
    ("mp4", 102),
    ("avi", 103),
    ("webm", 104),
    ("mov", 105),
    ("ts", 106),
    // Аудио (111..=125)
    ("flac", 111),
    ("mp3", 112),
    ("wav", 113),
    ("ogg", 114),
    ("opus", 115),
    ("m4a", 116),
    ("aac", 117),
    ("alac", 118),
    ("aiff", 119),
    ("ape", 120),
    ("wv", 121),
    ("mpc", 122),
    ("wma", 123),
    ("dsf", 124),
    ("cue", 125),
];

fn pack_resource_id(stem: &str) -> Option<u16> {
    PACK_ICON_IDS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(stem))
        .map(|(_, id)| *id)
}

fn channel_diff(a: Rgba<u8>, b: Rgba<u8>) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

/// Если картинка пришла без альфа-канала (24 BPP) со сплошным чёрным или белым фоном по всем 4 углам,
/// аккуратно снимает внешний фон заливкой от границ, не трогая внутренности объекта.
fn strip_opaque_border_bg(img: &mut RgbaImage) -> bool {
    let (w, h) = img.dimensions();
    if w < 4 || h < 4 {
        return false;
    }

    let corners = [
        *img.get_pixel(0, 0),
        *img.get_pixel(w - 1, 0),
        *img.get_pixel(0, h - 1),
        *img.get_pixel(w - 1, h - 1),
    ];
    if corners.iter().any(|p| p[3] < 245) {
        return false;
    }

    let bg = corners[0];
    if corners.iter().skip(1).any(|&c| channel_diff(bg, c) > 12) {
        return false;
    }
    let is_near_white = bg[0] >= 242 && bg[1] >= 242 && bg[2] >= 242;
    let is_near_black = bg[0] <= 12 && bg[1] <= 12 && bg[2] <= 12;
    if !is_near_white && !is_near_black {
        return false;
    }

    let total = (w as usize) * (h as usize);
    let mut visited = vec![false; total];
    let mut queue = VecDeque::new();
    let tol = 14u8;

    let try_push = |x: u32,
                    y: u32,
                    img: &RgbaImage,
                    visited: &mut [bool],
                    queue: &mut VecDeque<(u32, u32)>| {
        let idx = (y as usize) * (w as usize) + (x as usize);
        if visited[idx] {
            return;
        }
        let px = *img.get_pixel(x, y);
        if px[3] >= 240 && channel_diff(px, bg) <= tol {
            visited[idx] = true;
            queue.push_back((x, y));
        }
    };

    for x in 0..w {
        try_push(x, 0, img, &mut visited, &mut queue);
        try_push(x, h - 1, img, &mut visited, &mut queue);
    }
    for y in 1..h - 1 {
        try_push(0, y, img, &mut visited, &mut queue);
        try_push(w - 1, y, img, &mut visited, &mut queue);
    }

    while let Some((x, y)) = queue.pop_front() {
        img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
        if x > 0 {
            try_push(x - 1, y, img, &mut visited, &mut queue);
        }
        if x + 1 < w {
            try_push(x + 1, y, img, &mut visited, &mut queue);
        }
        if y > 0 {
            try_push(x, y - 1, img, &mut visited, &mut queue);
        }
        if y + 1 < h {
            try_push(x, y + 1, img, &mut visited, &mut queue);
        }
    }
    true
}

/// Обрезает пустые прозрачные поля и центрирует иконку на квадратном холсте,
/// чтобы знак выглядел максимально крупно на панели задач, в трее и в Проводнике.
fn trim_and_square(src: &RgbaImage, padding_ratio: f32) -> RgbaImage {
    let (w, h) = src.dimensions();
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;

    for y in 0..h {
        for x in 0..w {
            if src.get_pixel(x, y)[3] > ALPHA_TRIM_THRESHOLD {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                found = true;
            }
        }
    }

    if !found {
        return src.clone();
    }

    let bw = max_x - min_x + 1;
    let bh = max_y - min_y + 1;
    let side = bw.max(bh);
    let pad = ((side as f32) * padding_ratio.clamp(0.0, 0.25)).round() as u32;
    let canvas_side = side + pad * 2;

    let mut out = RgbaImage::from_pixel(canvas_side, canvas_side, Rgba([0, 0, 0, 0]));
    let off_x = (canvas_side - bw) / 2;
    let off_y = (canvas_side - bh) / 2;

    for y in 0..bh {
        for x in 0..bw {
            out.put_pixel(off_x + x, off_y + y, *src.get_pixel(min_x + x, min_y + y));
        }
    }
    out
}

/// Упаковывает набор RGBA-фреймов в стандартный мультиразмерный Windows `.ico` (PNG-payloads).
fn encode_ico(frames: &[(u32, RgbaImage)]) -> Result<Vec<u8>> {
    let mut png_blobs = Vec::with_capacity(frames.len());
    for (sz, img) in frames {
        let mut cursor = Cursor::new(Vec::new());
        img.write_to(&mut cursor, ImageFormat::Png)
            .with_context(|| format!("PNG encode failed for {sz}x{sz}"))?;
        png_blobs.push((*sz, cursor.into_inner()));
    }

    let count = png_blobs.len() as u16;
    let header_len = 6 + png_blobs.len() * 16;
    let total_payload: usize = png_blobs.iter().map(|(_, b)| b.len()).sum();
    let mut out = Vec::with_capacity(header_len + total_payload);

    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    // ICONDIRENTRY[]
    let mut offset = header_len as u32;
    for (sz, blob) in &png_blobs {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim);
        out.push(dim);
        out.push(0); // color palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset = offset.saturating_add(blob.len() as u32);
    }

    for (_, blob) in png_blobs {
        out.extend_from_slice(&blob);
    }

    Ok(out)
}

struct PackedIcon {
    orig_w: u32,
    orig_h: u32,
    sq_side: u32,
    stripped_bg: bool,
    ico_bytes: Vec<u8>,
}

fn pack_image_to_ico_bytes(src_path: &Path) -> Result<PackedIcon> {
    let raw_bytes =
        fs::read(src_path).with_context(|| format!("Failed to read {}", src_path.display()))?;
    // Определяем реальный формат по магическим байтам (переживает переименованный .webp -> .png)
    let mut decoded = image::load_from_memory(&raw_bytes)
        .with_context(|| format!("Failed to decode image {}", src_path.display()))?
        .to_rgba8();

    let (orig_w, orig_h) = decoded.dimensions();
    let stripped_bg = strip_opaque_border_bg(&mut decoded);
    let squared = trim_and_square(&decoded, PADDING_RATIO);
    let sq_side = squared.width();

    let frames: Vec<(u32, RgbaImage)> = ICO_SIZES
        .iter()
        .map(|&sz| {
            let resized = imageops::resize(&squared, sz, sz, FilterType::Lanczos3);
            let crisp = if sz <= 32 {
                imageops::unsharpen(&resized, 0.75, 2)
            } else {
                resized
            };
            (sz, crisp)
        })
        .collect();

    let ico_bytes = encode_ico(&frames)?;
    Ok(PackedIcon {
        orig_w,
        orig_h,
        sq_side,
        stripped_bg,
        ico_bytes,
    })
}

fn write_file_ensuring_dir(dst_path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dst_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(dst_path, bytes).with_context(|| format!("Failed to write {}", dst_path.display()))
}

fn align_up(val: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (val + align - 1) & !(align - 1)
}

fn push_rsrc_dir_header(buf: &mut Vec<u8>, id_entries: u16) {
    buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    buf.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    buf.extend_from_slice(&0u16.to_le_bytes()); // MajorVersion
    buf.extend_from_slice(&0u16.to_le_bytes()); // MinorVersion
    buf.extend_from_slice(&0u16.to_le_bytes()); // NumberOfNamedEntries
    buf.extend_from_slice(&id_entries.to_le_bytes()); // NumberOfIdEntries
}

fn push_rsrc_dir_entry(buf: &mut Vec<u8>, id: u32, offset: u32, is_subdir: bool) {
    let flag = if is_subdir { 0x8000_0000u32 } else { 0u32 };
    buf.extend_from_slice(&id.to_le_bytes());
    buf.extend_from_slice(&(flag | offset).to_le_bytes());
}

/// Собирает минимальную детерминированную ресурсную PE32+ DLL (`IMAGE_FILE_DLL`, `/NOENTRY`)
/// с единственной секцией `.rsrc`, содержащей `RT_ICON` (3) и `RT_GROUP_ICON` (14).
fn build_icon_pack_dll(groups: &[(u16, &[u8])]) -> Result<Vec<u8>> {
    const DOS_HEADER_LEN: usize = 0x80;
    const FILE_ALIGNMENT: usize = 0x200;
    const SECTION_ALIGNMENT: usize = 0x1000;
    const RSRC_RVA: usize = 0x1000;
    const RT_ICON: u32 = 3;
    const RT_GROUP_ICON: u32 = 14;
    const LANG_EN_US: u32 = 0x0409;

    if groups.is_empty() {
        bail!("Cannot build opvs_icons.dll without any icon groups");
    }

    let mut sorted_groups: Vec<(u16, &[u8])> = groups.to_vec();
    sorted_groups.sort_by_key(|(id, _)| *id);
    for pair in sorted_groups.windows(2) {
        if pair[0].0 == pair[1].0 {
            bail!("Duplicate icon group resource ID {}", pair[0].0);
        }
    }

    let mut rt_icons: Vec<(u16, Vec<u8>)> = Vec::new();
    let mut rt_groups: Vec<(u16, Vec<u8>)> = Vec::with_capacity(sorted_groups.len());
    let mut next_icon_id: u16 = 1;

    for (group_id, ico) in sorted_groups {
        if ico.len() < 6 {
            bail!("Invalid ICO payload for resource ID {group_id}: truncated header");
        }
        let reserved = u16::from_le_bytes([ico[0], ico[1]]);
        let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        if reserved != 0 || ico_type != 1 || count == 0 {
            bail!("Invalid ICO header for resource ID {group_id}");
        }
        let dir_end = 6 + count * 16;
        if ico.len() < dir_end {
            bail!("Invalid ICO payload for resource ID {group_id}: truncated directory");
        }

        // GRPICONDIR (6 байт) + GRPICONDIRENTRY[] (14 байт каждый)
        let mut grp_data = Vec::with_capacity(6 + count * 14);
        grp_data.extend_from_slice(&ico[0..6]);

        for i in 0..count {
            let entry_off = 6 + i * 16;
            let bytes_in_res = u32::from_le_bytes([
                ico[entry_off + 8],
                ico[entry_off + 9],
                ico[entry_off + 10],
                ico[entry_off + 11],
            ]) as usize;
            let img_off = u32::from_le_bytes([
                ico[entry_off + 12],
                ico[entry_off + 13],
                ico[entry_off + 14],
                ico[entry_off + 15],
            ]) as usize;
            let img_end = img_off
                .checked_add(bytes_in_res)
                .filter(|&end| end <= ico.len())
                .with_context(|| {
                    format!("ICO frame #{i} out of bounds for resource ID {group_id}")
                })?;

            let icon_id = next_icon_id;
            next_icon_id = next_icon_id
                .checked_add(1)
                .context("Exceeded u16 limit for RT_ICON resource IDs")?;

            rt_icons.push((icon_id, ico[img_off..img_end].to_vec()));
            grp_data.extend_from_slice(&ico[entry_off..entry_off + 12]);
            grp_data.extend_from_slice(&icon_id.to_le_bytes());
        }

        rt_groups.push((group_id, grp_data));
    }

    let n_icons = rt_icons.len();
    let n_groups = rt_groups.len();
    let total_leaves = n_icons + n_groups;

    // 1. Точный расчёт смещений внутри `.rsrc` (все директории сортируются по ID по возрастанию)
    let off_root = 0usize;
    let off_type_icon = off_root + 16 + 2 * 8;
    let off_type_group = off_type_icon + 16 + n_icons * 8;
    let off_langs_start = off_type_group + 16 + n_groups * 8;
    let off_data_entries_start = off_langs_start + total_leaves * 24;
    let off_payloads_start = align_up(off_data_entries_start + total_leaves * 16, 4);

    let mut payload_offsets = Vec::with_capacity(total_leaves);
    let mut cursor = off_payloads_start;
    for (_, data) in rt_icons.iter().chain(rt_groups.iter()) {
        cursor = align_up(cursor, 4);
        payload_offsets.push((cursor, data.len()));
        cursor += data.len();
    }
    let rsrc_raw_len = cursor;

    let mut rsrc = Vec::with_capacity(rsrc_raw_len);

    // Level 1: Root directory (RT_ICON=3, RT_GROUP_ICON=14)
    push_rsrc_dir_header(&mut rsrc, 2);
    push_rsrc_dir_entry(&mut rsrc, RT_ICON, off_type_icon as u32, true);
    push_rsrc_dir_entry(&mut rsrc, RT_GROUP_ICON, off_type_group as u32, true);
    debug_assert_eq!(rsrc.len(), off_type_icon);

    // Level 2a: RT_ICON IDs
    push_rsrc_dir_header(&mut rsrc, n_icons as u16);
    for (idx, (id, _)) in rt_icons.iter().enumerate() {
        let lang_off = off_langs_start + idx * 24;
        push_rsrc_dir_entry(&mut rsrc, *id as u32, lang_off as u32, true);
    }
    debug_assert_eq!(rsrc.len(), off_type_group);

    // Level 2b: RT_GROUP_ICON IDs
    push_rsrc_dir_header(&mut rsrc, n_groups as u16);
    for (idx, (id, _)) in rt_groups.iter().enumerate() {
        let lang_off = off_langs_start + (n_icons + idx) * 24;
        push_rsrc_dir_entry(&mut rsrc, *id as u32, lang_off as u32, true);
    }
    debug_assert_eq!(rsrc.len(), off_langs_start);

    // Level 3: Language directories (по одному листу на каждый ресурс)
    for leaf_idx in 0..total_leaves {
        push_rsrc_dir_header(&mut rsrc, 1);
        let data_entry_off = off_data_entries_start + leaf_idx * 16;
        push_rsrc_dir_entry(&mut rsrc, LANG_EN_US, data_entry_off as u32, false);
    }
    debug_assert_eq!(rsrc.len(), off_data_entries_start);

    // IMAGE_RESOURCE_DATA_ENTRY[] (OffsetToData — это RVA = RSRC_RVA + offset_in_rsrc)
    for &(payload_off, payload_len) in &payload_offsets {
        let rva = (RSRC_RVA + payload_off) as u32;
        rsrc.extend_from_slice(&rva.to_le_bytes());
        rsrc.extend_from_slice(&(payload_len as u32).to_le_bytes());
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // CodePage
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // Reserved
    }

    // Payloads (с выравниванием по 4 байта)
    for ((_, data), &(expected_off, _)) in rt_icons
        .iter()
        .chain(rt_groups.iter())
        .zip(payload_offsets.iter())
    {
        while rsrc.len() < expected_off {
            rsrc.push(0);
        }
        rsrc.extend_from_slice(data);
    }
    debug_assert_eq!(rsrc.len(), rsrc_raw_len);

    // 2. Сборка заголовков PE32+ (DOS + PE + COFF + Optional64 + .rsrc Section)
    let rsrc_file_size = align_up(rsrc_raw_len, FILE_ALIGNMENT);
    let rsrc_virt_span = align_up(rsrc_raw_len, SECTION_ALIGNMENT);
    let size_of_image = RSRC_RVA + rsrc_virt_span;

    let mut pe = Vec::with_capacity(FILE_ALIGNMENT + rsrc_file_size);

    // DOS Header (0x00..0x80)
    let mut dos = [0u8; DOS_HEADER_LEN];
    dos[0..2].copy_from_slice(b"MZ");
    dos[0x02..0x04].copy_from_slice(&0x0090u16.to_le_bytes());
    dos[0x04..0x06].copy_from_slice(&0x0003u16.to_le_bytes());
    dos[0x08..0x0A].copy_from_slice(&0x0004u16.to_le_bytes());
    dos[0x0C..0x0E].copy_from_slice(&0xFFFFu16.to_le_bytes());
    dos[0x10..0x12].copy_from_slice(&0x00B8u16.to_le_bytes());
    dos[0x18..0x1A].copy_from_slice(&0x0040u16.to_le_bytes());
    dos[0x3C..0x40].copy_from_slice(&(DOS_HEADER_LEN as u32).to_le_bytes());
    pe.extend_from_slice(&dos);

    // PE Signature
    pe.extend_from_slice(b"PE\0\0");

    // COFF File Header (20 байт)
    pe.extend_from_slice(&0x8664u16.to_le_bytes()); // Machine = AMD64
    pe.extend_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1 (.rsrc)
    pe.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp = 0 (детерминировано)
    pe.extend_from_slice(&0u32.to_le_bytes()); // PointerToSymbolTable
    pe.extend_from_slice(&0u32.to_le_bytes()); // NumberOfSymbols
    pe.extend_from_slice(&0x00F0u16.to_le_bytes()); // SizeOfOptionalHeader = 240
    pe.extend_from_slice(&0x2022u16.to_le_bytes()); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE | DLL

    // Optional Header PE32+ (240 байт)
    pe.extend_from_slice(&0x020Bu16.to_le_bytes()); // Magic = PE32+
    pe.push(14); // MajorLinkerVersion
    pe.push(0); // MinorLinkerVersion
    pe.extend_from_slice(&0u32.to_le_bytes()); // SizeOfCode
    pe.extend_from_slice(&(rsrc_file_size as u32).to_le_bytes()); // SizeOfInitializedData
    pe.extend_from_slice(&0u32.to_le_bytes()); // SizeOfUninitializedData
    pe.extend_from_slice(&0u32.to_le_bytes()); // AddressOfEntryPoint = 0 (/NOENTRY)
    pe.extend_from_slice(&0u32.to_le_bytes()); // BaseOfCode
    pe.extend_from_slice(&0x0000_0001_8000_0000u64.to_le_bytes()); // ImageBase
    pe.extend_from_slice(&(SECTION_ALIGNMENT as u32).to_le_bytes()); // SectionAlignment
    pe.extend_from_slice(&(FILE_ALIGNMENT as u32).to_le_bytes()); // FileAlignment
    pe.extend_from_slice(&6u16.to_le_bytes()); // MajorOperatingSystemVersion
    pe.extend_from_slice(&0u16.to_le_bytes()); // MinorOperatingSystemVersion
    pe.extend_from_slice(&1u16.to_le_bytes()); // MajorImageVersion
    pe.extend_from_slice(&0u16.to_le_bytes()); // MinorImageVersion
    pe.extend_from_slice(&6u16.to_le_bytes()); // MajorSubsystemVersion
    pe.extend_from_slice(&0u16.to_le_bytes()); // MinorSubsystemVersion
    pe.extend_from_slice(&0u32.to_le_bytes()); // Win32VersionValue
    pe.extend_from_slice(&(size_of_image as u32).to_le_bytes()); // SizeOfImage
    pe.extend_from_slice(&(FILE_ALIGNMENT as u32).to_le_bytes()); // SizeOfHeaders
    pe.extend_from_slice(&0u32.to_le_bytes()); // CheckSum
    pe.extend_from_slice(&2u16.to_le_bytes()); // Subsystem = WINDOWS_GUI
    pe.extend_from_slice(&0x0560u16.to_le_bytes()); // HIGH_ENTROPY_VA | DYNAMIC_BASE | NX_COMPAT | NO_SEH
    pe.extend_from_slice(&0u64.to_le_bytes()); // SizeOfStackReserve
    pe.extend_from_slice(&0u64.to_le_bytes()); // SizeOfStackCommit
    pe.extend_from_slice(&0u64.to_le_bytes()); // SizeOfHeapReserve
    pe.extend_from_slice(&0u64.to_le_bytes()); // SizeOfHeapCommit
    pe.extend_from_slice(&0u32.to_le_bytes()); // LoaderFlags
    pe.extend_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

    // DataDirectory[0..16] (128 байт) — заполняем только #2 (Resource Table)
    for dir_idx in 0..16usize {
        if dir_idx == 2 {
            pe.extend_from_slice(&(RSRC_RVA as u32).to_le_bytes());
            pe.extend_from_slice(&(rsrc_raw_len as u32).to_le_bytes());
        } else {
            pe.extend_from_slice(&0u32.to_le_bytes());
            pe.extend_from_slice(&0u32.to_le_bytes());
        }
    }

    // Section Header: .rsrc (40 байт)
    pe.extend_from_slice(b".rsrc\0\0\0");
    pe.extend_from_slice(&(rsrc_raw_len as u32).to_le_bytes()); // VirtualSize
    pe.extend_from_slice(&(RSRC_RVA as u32).to_le_bytes()); // VirtualAddress
    pe.extend_from_slice(&(rsrc_file_size as u32).to_le_bytes()); // SizeOfRawData
    pe.extend_from_slice(&(FILE_ALIGNMENT as u32).to_le_bytes()); // PointerToRawData
    pe.extend_from_slice(&0u32.to_le_bytes()); // PointerToRelocations
    pe.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    pe.extend_from_slice(&0u16.to_le_bytes()); // NumberOfRelocations
    pe.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    pe.extend_from_slice(&0x4000_0040u32.to_le_bytes()); // CNT_INITIALIZED_DATA | MEM_READ

    debug_assert!(pe.len() <= FILE_ALIGNMENT);
    pe.resize(FILE_ALIGNMENT, 0);

    pe.extend_from_slice(&rsrc);
    pe.resize(FILE_ALIGNMENT + rsrc_file_size, 0);

    Ok(pe)
}

fn resolve_assets_dir() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let direct = cwd.join("assets");
    if direct.is_dir() {
        return direct;
    }
    PathBuf::from("assets")
}

fn find_source_icon(assets_dir: &Path) -> Result<PathBuf> {
    for name in ["opvs_icon.png", "opvs_icon.webp"] {
        let cand = assets_dir.join(name);
        if cand.is_file() {
            return Ok(cand);
        }
    }
    bail!(
        "Source icon not found in {} (expected opvs_icon.png or opvs_icon.webp)",
        assets_dir.display()
    );
}

fn is_supported_src_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "webp"))
        .unwrap_or(false)
}

fn main() -> Result<()> {
    let emit_loose_ico = std::env::args().any(|a| a == "--emit-ico");

    let assets_dir = resolve_assets_dir();
    let src_path = find_source_icon(&assets_dir)?;
    let ico_path = assets_dir.join("opvs.ico");

    let app_packed = pack_image_to_ico_bytes(&src_path)?;
    write_file_ensuring_dir(&ico_path, &app_packed.ico_bytes)?;
    println!(
        "App icon: {} ({}x{} -> {}x{}{}) => {} ({} bytes, {} sizes)",
        src_path.display(),
        app_packed.orig_w,
        app_packed.orig_h,
        app_packed.sq_side,
        app_packed.sq_side,
        if app_packed.stripped_bg {
            ", bg stripped"
        } else {
            ""
        },
        ico_path.display(),
        app_packed.ico_bytes.len(),
        ICO_SIZES.len()
    );

    let mut dll_groups: Vec<(u16, Vec<u8>)> = vec![(APP_ICON_RES_ID, app_packed.ico_bytes)];

    let pack_src_dir = assets_dir.join("icons_src");
    let pack_out_dir = assets_dir.join("icons");
    if pack_src_dir.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&pack_src_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_supported_src_ext(p))
            .collect();
        entries.sort();

        for src in entries {
            let Some(stem) = src.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let clean_name = stem.trim().to_ascii_lowercase();
            if clean_name.is_empty() {
                continue;
            }
            let packed = pack_image_to_ico_bytes(&src)?;
            if emit_loose_ico {
                let dst = pack_out_dir.join(format!("{clean_name}.ico"));
                write_file_ensuring_dir(&dst, &packed.ico_bytes)?;
            }
            if let Some(res_id) = pack_resource_id(&clean_name) {
                println!(
                    "  Pack [{clean_name} -> #{res_id}]: {}x{} -> {}x{}{} ({} bytes)",
                    packed.orig_w,
                    packed.orig_h,
                    packed.sq_side,
                    packed.sq_side,
                    if packed.stripped_bg {
                        ", bg stripped"
                    } else {
                        ""
                    },
                    packed.ico_bytes.len()
                );
                dll_groups.push((res_id, packed.ico_bytes));
            } else {
                println!(
                    "  [WARN] Unknown Icon Pack stem '{clean_name}' skipped from DLL (add ID in PACK_ICON_IDS)"
                );
            }
        }
    } else {
        println!(
            "Icon Pack: drop <ext>.png/.webp into {} to include format icons in opvs_icons.dll",
            pack_src_dir.display()
        );
    }

    let refs: Vec<(u16, &[u8])> = dll_groups
        .iter()
        .map(|(id, bytes)| (*id, bytes.as_slice()))
        .collect();
    let dll_bytes = build_icon_pack_dll(&refs)?;
    let dll_path = assets_dir.join("opvs_icons.dll");
    write_file_ensuring_dir(&dll_path, &dll_bytes)?;
    println!(
        "Icon Pack DLL: {} ({} icons, {:.2} MB)",
        dll_path.display(),
        dll_groups.len(),
        dll_bytes.len() as f64 / (1024.0 * 1024.0)
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_opaque_border_bg_removes_flat_black_and_keeps_inner_details() {
        let mut img = RgbaImage::from_pixel(32, 32, Rgba([0, 0, 0, 255]));
        // Золотой ободок в [6..26], внутри [10..22] — чёрный винил (не должен удалиться!)
        for y in 6..26 {
            for x in 6..26 {
                let on_rim = !(10..22).contains(&x) || !(10..22).contains(&y);
                if on_rim {
                    img.put_pixel(x, y, Rgba([245, 166, 35, 255]));
                }
            }
        }
        assert!(strip_opaque_border_bg(&mut img));
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(7, 7)[3], 255);
        assert_eq!(img.get_pixel(16, 16)[3], 255);
    }

    #[test]
    fn trim_and_square_removes_empty_margins_and_centers_content() {
        let mut img = RgbaImage::from_pixel(100, 100, Rgba([0, 0, 0, 0]));
        for y in 20..60 {
            for x in 30..50 {
                img.put_pixel(x, y, Rgba([245, 166, 35, 255]));
            }
        }
        let sq = trim_and_square(&img, 0.0);
        assert_eq!(sq.dimensions(), (40, 40));
        assert_eq!(sq.get_pixel(9, 20)[3], 0);
        assert_eq!(sq.get_pixel(10, 20)[3], 255);
        assert_eq!(sq.get_pixel(29, 20)[3], 255);
        assert_eq!(sq.get_pixel(30, 20)[3], 0);
    }

    #[test]
    fn encodes_valid_multi_size_ico_header_and_png_payloads() {
        let img16 = RgbaImage::from_pixel(16, 16, Rgba([20, 20, 20, 255]));
        let img32 = RgbaImage::from_pixel(32, 32, Rgba([20, 20, 20, 255]));
        let ico = encode_ico(&[(16, img16), (32, img32)]).unwrap();
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 2, 0]);
        assert_eq!(ico[6], 16);
        assert_eq!(ico[7], 16);
        assert_eq!(ico[22], 32);
        assert_eq!(ico[23], 32);
        let first_offset = u32::from_le_bytes([ico[18], ico[19], ico[20], ico[21]]) as usize;
        assert_eq!(&ico[first_offset..first_offset + 8], b"\x89PNG\r\n\x1a\n");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn generated_resource_dll_loads_in_windows_shell_by_resource_id() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        const LOAD_LIBRARY_AS_DATAFILE: u32 = 0x0000_0002;
        const LOAD_LIBRARY_AS_IMAGE_RESOURCE: u32 = 0x0000_0020;
        const IMAGE_ICON: u32 = 1;

        #[link(name = "kernel32")]
        extern "system" {
            fn LoadLibraryExW(lp_lib_file_name: *const u16, hfile: isize, dw_flags: u32) -> isize;
            fn FreeLibrary(hlib_module: isize) -> i32;
        }

        #[link(name = "user32")]
        extern "system" {
            fn LoadImageW(
                hinst: isize,
                name: *const u16,
                r#type: u32,
                cx: i32,
                cy: i32,
                fu_load: u32,
            ) -> isize;
            fn DestroyIcon(hicon: isize) -> i32;
        }

        #[link(name = "shell32")]
        extern "system" {
            fn ExtractIconExW(
                lpsz_file: *const u16,
                n_icon_index: i32,
                phicon_large: *mut isize,
                phicon_small: *mut isize,
                n_icons: u32,
            ) -> u32;
        }

        let ico_app = encode_ico(&[
            (16, RgbaImage::from_pixel(16, 16, Rgba([245, 166, 35, 255]))),
            (32, RgbaImage::from_pixel(32, 32, Rgba([245, 166, 35, 255]))),
        ])
        .unwrap();
        let ico_flac = encode_ico(&[
            (16, RgbaImage::from_pixel(16, 16, Rgba([40, 180, 255, 255]))),
            (32, RgbaImage::from_pixel(32, 32, Rgba([40, 180, 255, 255]))),
            (
                256,
                RgbaImage::from_pixel(256, 256, Rgba([40, 180, 255, 255])),
            ),
        ])
        .unwrap();

        let dll = build_icon_pack_dll(&[(111, &ico_flac), (100, &ico_app)]).unwrap();
        let tmp = std::env::temp_dir().join(format!("opvs_icons_test_{}.dll", std::process::id()));
        fs::write(&tmp, &dll).unwrap();

        let wide: Vec<u16> = OsStr::new(&tmp)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let hmod = LoadLibraryExW(
                wide.as_ptr(),
                0,
                LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            );
            assert_ne!(hmod, 0, "LoadLibraryExW failed on generated opvs_icons.dll");

            for res_id in [100usize, 111usize] {
                let hicon = LoadImageW(hmod, res_id as *const u16, IMAGE_ICON, 32, 32, 0);
                assert_ne!(hicon, 0, "LoadImageW failed for resource ID {res_id}");
                let _ = DestroyIcon(hicon);
            }
            let _ = FreeLibrary(hmod);

            // Проверяем ровно то, как Windows Explorer читает DefaultIcon = `opvs_icons.dll,-111`
            let total = ExtractIconExW(
                wide.as_ptr(),
                -1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            );
            assert_eq!(total, 2, "ExtractIconExW must see 2 icon groups");

            let mut h_large: isize = 0;
            let mut h_small: isize = 0;
            let extracted = ExtractIconExW(wide.as_ptr(), -111, &mut h_large, &mut h_small, 1);
            assert!(
                extracted >= 1 && h_large != 0,
                "ExtractIconExW(-111) failed"
            );
            if h_large != 0 {
                let _ = DestroyIcon(h_large);
            }
            if h_small != 0 {
                let _ = DestroyIcon(h_small);
            }
        }

        let _ = fs::remove_file(&tmp);
    }
}
