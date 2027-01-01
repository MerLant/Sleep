//! Annex B ("start code") byte stream helpers.

pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// Iterates over the NAL units, without their start codes.
pub fn nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = after_start_code(data).unwrap_or(&[]);
    std::iter::from_fn(move || {
        while !rest.is_empty() {
            let end = find(rest).unwrap_or(rest.len());
            let nal = &rest[..end];
            rest = after_start_code(&rest[end..]).unwrap_or(&[]);
            // A four-byte start code leaves one zero behind; NAL units
            // themselves never end in a zero byte.
            let trimmed = nal.iter().rposition(|b| *b != 0).map_or(&[][..], |i| &nal[..=i]);
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        None
    })
}

/// Position of the next `00 00 01`.
fn find(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 2 < data.len() {
        // Look at the last byte first: most positions allow skipping three.
        match data[i + 2] {
            0 => i += 1,
            1 if data[i] == 0 && data[i + 1] == 0 => return Some(i),
            _ => i += 3,
        }
    }
    None
}

fn after_start_code(data: &[u8]) -> Option<&[u8]> {
    find(data).map(|i| &data[i + 3..])
}
