use super::join::Unsupported;

#[derive(Debug, Clone, Copy)]
pub struct Found<'a> {
    pub kind: [u8; 4],
    pub at: usize,
    pub whole: &'a [u8],
    pub body: &'a [u8],
}

pub fn split(data: &[u8]) -> Result<Vec<Found<'_>>, Unsupported> {
    const BROKEN: Unsupported = Unsupported("a broken MP4 piece");
    let mut found = Vec::new();
    let mut at = 0;
    while at + 8 <= data.len() {
        let kind = [data[at + 4], data[at + 5], data[at + 6], data[at + 7]];
        let (head, size) = match u32_at(data, at).ok_or(BROKEN)? {
            0 => (8, data.len() - at),
            1 => (16, usize::try_from(u64_at(data, at + 8).ok_or(BROKEN)?).map_err(|_| BROKEN)?),
            n => (8, n as usize),
        };
        let end = at.checked_add(size).filter(|e| *e <= data.len() && size >= head).ok_or(BROKEN)?;
        found.push(Found { kind, at, whole: &data[at..end], body: &data[at + head..end] });
        at = end;
    }
    Ok(found)
}

pub fn inside<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter()
        .try_fold(data, |d, kind| split(d).ok()?.into_iter().find(|b| b.kind == **kind).map(|b| b.body))
}

pub fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

pub fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

pub fn u64_at(d: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(d.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

pub fn make(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&u32::try_from(size).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(kind);
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

pub fn numbers(list: &[u32]) -> Vec<u8> {
    list.iter().flat_map(|n| n.to_be_bytes()).collect()
}
