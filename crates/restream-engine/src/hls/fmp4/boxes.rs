//! MP4 box header parsing and in-place patching helpers for fMP4 metadata.

pub(super) fn write_at(buf: &mut [u8], offset: usize, bytes: &[u8]) -> Result<(), String> {
    let end = offset
        .checked_add(bytes.len())
        .ok_or_else(|| "fMP4 patch offset overflow".to_string())?;
    let slot = buf
        .get_mut(offset..end)
        .ok_or_else(|| "fMP4 patch out of range".to_string())?;
    slot.copy_from_slice(bytes);
    Ok(())
}

pub(super) fn write_box_size(
    buf: &mut [u8],
    box_offset: usize,
    header_len: usize,
    size: usize,
) -> Result<(), String> {
    if header_len == 8 {
        let size32 = u32::try_from(size).map_err(|_| "fMP4 box size exceeds u32".to_string())?;
        write_at(buf, box_offset, &size32.to_be_bytes())
    } else if header_len == 16 {
        write_at(buf, box_offset, &1u32.to_be_bytes())?;
        let size64 = u64::try_from(size).map_err(|_| "fMP4 box size exceeds u64".to_string())?;
        let large_offset = box_offset
            .checked_add(8)
            .ok_or_else(|| "fMP4 large size offset overflow".to_string())?;
        write_at(buf, large_offset, &size64.to_be_bytes())
    } else {
        Err("unsupported fMP4 box header length".to_string())
    }
}

pub(super) fn read_box_header(
    buf: &[u8],
    offset: usize,
) -> Result<(usize, usize, [u8; 4]), String> {
    let header = buf
        .get(
            offset
                ..offset
                    .checked_add(8)
                    .ok_or_else(|| "box header overflow".to_string())?,
        )
        .ok_or_else(|| "truncated fMP4 box header".to_string())?;
    let size32 = u32::from_be_bytes(
        header
            .get(..4)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| "truncated box size".to_string())?,
    );
    let box_type: [u8; 4] = header
        .get(4..8)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| "truncated box type".to_string())?;
    let (size, header_len) = match size32 {
        0 => (
            buf.len()
                .checked_sub(offset)
                .ok_or_else(|| "box offset past end".to_string())?,
            8,
        ),
        1 => {
            let large = buf
                .get(
                    offset
                        .checked_add(8)
                        .ok_or_else(|| "box size offset overflow".to_string())?
                        ..offset
                            .checked_add(16)
                            .ok_or_else(|| "box large size end overflow".to_string())?,
                )
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| "truncated large box size".to_string())?;
            let size64 = u64::from_be_bytes(large);
            (
                usize::try_from(size64).map_err(|_| "box size exceeds usize".to_string())?,
                16,
            )
        }
        size => (size as usize, 8),
    };
    if size < header_len {
        return Err("box smaller than its header".to_string());
    }
    let end = offset
        .checked_add(size)
        .ok_or_else(|| "box end overflow".to_string())?;
    if end > buf.len() {
        return Err("box exceeds buffer".to_string());
    }
    Ok((size, header_len, box_type))
}
