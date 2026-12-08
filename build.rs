use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const LANG_EN_US: u16 = 0x0409;
const MEMFLAGS_ICON: u16 = 0x1010;
const MEMFLAGS_GROUP_ICON: u16 = 0x1030;

struct IcoFrame<'a> {
    width: u8,
    height: u8,
    color_count: u8,
    reserved: u8,
    planes: u16,
    bit_count: u16,
    data: &'a [u8],
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, String> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| "ICO offset overflow reading u16".to_string())?;
    let slice = buf
        .get(offset..end)
        .ok_or_else(|| format!("ICO truncated reading u16 at offset {offset}"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, String> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| "ICO offset overflow reading u32".to_string())?;
    let slice = buf
        .get(offset..end)
        .ok_or_else(|| format!("ICO truncated reading u32 at offset {offset}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn parse_ico_frames(ico: &[u8]) -> Result<Vec<IcoFrame<'_>>, String> {
    if ico.len() < 6 {
        return Err(format!("ICO file too small ({} bytes)", ico.len()));
    }
    let id_reserved = read_u16_le(ico, 0)?;
    let id_type = read_u16_le(ico, 2)?;
    let id_count = read_u16_le(ico, 4)?;
    if id_reserved != 0 || id_type != 1 {
        return Err(format!(
            "Invalid ICO header (reserved={id_reserved}, type={id_type}; expected 0, 1)"
        ));
    }
    if id_count == 0 {
        return Err("ICO file contains zero icon frames".to_string());
    }

    let count = usize::from(id_count);
    let table_end = 6usize
        .checked_add(
            count
                .checked_mul(16)
                .ok_or_else(|| "ICO directory size overflow".to_string())?,
        )
        .ok_or_else(|| "ICO directory end overflow".to_string())?;
    if ico.len() < table_end {
        return Err(format!(
            "ICO directory truncated (need {table_end} bytes, got {})",
            ico.len()
        ));
    }

    let mut frames = Vec::with_capacity(count);
    let mut idx = 0usize;
    while idx < count {
        let entry_off = 6 + idx * 16;
        let width = ico[entry_off];
        let height = ico[entry_off + 1];
        let color_count = ico[entry_off + 2];
        let reserved = ico[entry_off + 3];
        let planes = read_u16_le(ico, entry_off + 4)?;
        let bit_count = read_u16_le(ico, entry_off + 6)?;
        let bytes_in_res = read_u32_le(ico, entry_off + 8)? as usize;
        let image_offset = read_u32_le(ico, entry_off + 12)? as usize;

        if bytes_in_res == 0 {
            return Err(format!("ICO frame {idx} has zero byte length"));
        }
        let image_end = image_offset
            .checked_add(bytes_in_res)
            .ok_or_else(|| format!("ICO frame {idx} range overflow"))?;
        let data = ico.get(image_offset..image_end).ok_or_else(|| {
            format!(
                "ICO frame {idx} payload out of bounds ({image_offset}..{image_end}, file len {})",
                ico.len()
            )
        })?;

        frames.push(IcoFrame {
            width,
            height,
            color_count,
            reserved,
            planes,
            bit_count,
            data,
        });
        idx += 1;
    }

    Ok(frames)
}

fn pad_dword(out: &mut Vec<u8>) {
    let pad = (4 - (out.len() & 3)) & 3;
    let mut i = 0;
    while i < pad {
        out.push(0);
        i += 1;
    }
}

fn push_ordinal_res_record(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    memory_flags: u16,
    language_id: u16,
    payload: &[u8],
) -> Result<(), String> {
    let data_size = u32::try_from(payload.len())
        .map_err(|_| "Resource payload exceeds u32::MAX".to_string())?;
    let header_size: u32 = 32;

    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    // Ordinal TYPE: 0xFFFF followed by 16-bit type ID
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    // Ordinal NAME: 0xFFFF followed by 16-bit resource ID
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    // DataVersion (u32 = 0)
    out.extend_from_slice(&0u32.to_le_bytes());
    // MemoryFlags (u16) + LanguageId (u16)
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    // Version (u32 = 0) + Characteristics (u32 = 0)
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    out.extend_from_slice(payload);
    pad_dword(out);
    Ok(())
}

fn build_win32_res_from_ico(ico: &[u8]) -> Result<Vec<u8>, String> {
    let frames = parse_ico_frames(ico)?;
    let frame_count = u16::try_from(frames.len())
        .map_err(|_| "Too many ICO frames for Win32 resource".to_string())?;

    let mut res = Vec::with_capacity(ico.len() + 512);

    // 1. Mandatory 32-byte Win32 null resource header
    let null_header: [u8; 32] = [
        0x00, 0x00, 0x00, 0x00, // DataSize = 0
        0x20, 0x00, 0x00, 0x00, // HeaderSize = 32
        0xFF, 0xFF, 0x00, 0x00, // TYPE = ordinal 0
        0xFF, 0xFF, 0x00, 0x00, // NAME = ordinal 0
        0x00, 0x00, 0x00, 0x00, // DataVersion = 0
        0x00, 0x00, 0x00, 0x00, // MemoryFlags = 0, LanguageId = 0
        0x00, 0x00, 0x00, 0x00, // Version = 0
        0x00, 0x00, 0x00, 0x00, // Characteristics = 0
    ];
    res.extend_from_slice(&null_header);

    // 2. One RT_ICON (type 3, ID 1..=N, language 0x0409) record per frame, 4-byte aligned
    let mut grp_dir = Vec::with_capacity(6 + frames.len() * 14);
    grp_dir.extend_from_slice(&0u16.to_le_bytes()); // idReserved = 0
    grp_dir.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (Icon)
    grp_dir.extend_from_slice(&frame_count.to_le_bytes()); // idCount = N

    for (idx, frame) in frames.iter().enumerate() {
        let icon_id =
            u16::try_from(idx + 1).map_err(|_| "Icon ordinal ID exceeds u16::MAX".to_string())?;
        push_ordinal_res_record(
            &mut res,
            RT_ICON,
            icon_id,
            MEMFLAGS_ICON,
            LANG_EN_US,
            frame.data,
        )?;

        let bytes_in_res = u32::try_from(frame.data.len())
            .map_err(|_| "ICO frame exceeds u32::MAX".to_string())?;
        // Packed 14-byte GRPICONDIRENTRY
        grp_dir.push(frame.width);
        grp_dir.push(frame.height);
        grp_dir.push(frame.color_count);
        grp_dir.push(frame.reserved);
        grp_dir.extend_from_slice(&frame.planes.to_le_bytes());
        grp_dir.extend_from_slice(&frame.bit_count.to_le_bytes());
        grp_dir.extend_from_slice(&bytes_in_res.to_le_bytes());
        grp_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // 3. One RT_GROUP_ICON (type 14, ID 1, language 0x0409) record, 4-byte aligned
    push_ordinal_res_record(
        &mut res,
        RT_GROUP_ICON,
        1,
        MEMFLAGS_GROUP_ICON,
        LANG_EN_US,
        &grp_dir,
    )?;

    Ok(res)
}

fn main() {
    println!("cargo:rerun-if-changed=docs/assets/droiddom.ico");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let ico_path = manifest_dir
        .join("docs")
        .join("assets")
        .join("droiddom.ico");
    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|e| panic!("Failed reading '{}': {e}", ico_path.display()));

    let res_bytes = build_win32_res_from_ico(&ico_bytes).unwrap_or_else(|e| {
        panic!(
            "Failed building Win32 .res from '{}': {e}",
            ico_path.display()
        )
    });

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let res_path = out_dir.join("droiddom.res");
    fs::write(&res_path, &res_bytes)
        .unwrap_or_else(|e| panic!("Failed writing '{}': {e}", res_path.display()));

    println!("cargo:rustc-link-arg-bin=droiddom={}", res_path.display());
}
