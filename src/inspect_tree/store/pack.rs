//! Version 2 pack indexes. Seek to one entry, bounding both delta instructions
//! and their result before allocating. Verify the reconstructed object in Store.
use super::*;
use std::io::{Seek, SeekFrom};

fn bytes<const N: usize>(input: &mut impl Read) -> Result<[u8; N]> {
    let mut buf = [0; N];
    input.read_exact(&mut buf).map_err(|_| Unavailable)?;
    Ok(buf)
}

fn byte(input: &mut impl Read) -> Result<u8> {
    Ok(bytes::<1>(input)?[0])
}

fn seek(file: &mut File, pos: u64) -> Result<()> {
    file.seek(SeekFrom::Start(pos)).map_err(|_| Unavailable)?;
    Ok(())
}

fn offset(mut index: File, oid: &str) -> Result<Option<u64>> {
    if bytes::<8>(&mut index)? != *b"\xfftOc\0\0\0\x02" {
        return Err(Unavailable);
    }
    let width = (oid.len() / 2) as u64;
    seek(&mut index, 8 + 255 * 4)?;
    let count = u32::from_be_bytes(bytes(&mut index)?) as u64;
    let start = 8 + 256 * 4;
    let offsets = start + count * (width + 4);
    let (mut lo, mut hi) = (0, count);
    let mut buf = [0; 32];
    while lo < hi {
        let mid = (lo + hi) / 2;
        seek(&mut index, start + mid * width)?;
        let id = &mut buf[..width as usize];
        index.read_exact(id).map_err(|_| Unavailable)?;
        match hex(id).as_str().cmp(oid) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                seek(&mut index, offsets + 4 * mid)?;
                let pos = u32::from_be_bytes(bytes(&mut index)?) as u64;
                if pos < 1 << 31 {
                    return Ok(Some(pos));
                }
                seek(&mut index, offsets + 4 * count + 8 * (pos - (1 << 31)))?;
                return Ok(Some(u64::from_be_bytes(bytes(&mut index)?)));
            }
        }
    }
    Ok(None)
}

// Git size varints use seven bits per continuation byte. Pack entry headers
// reserve three type bits in the first byte.
fn size(input: &mut impl Read, mut first: u8, bits: u32) -> Result<usize> {
    let mut n = usize::from(first) & ((1 << bits) - 1);
    let mut shift = bits;
    while first & 128 != 0 {
        if shift > 24 {
            return Err(Limit);
        }
        first = byte(input)?;
        n |= usize::from(first & 127) << shift;
        shift += 7;
    }
    Ok(n)
}

impl Store {
    pub(super) fn packed(&mut self, oid: &str, limit: usize, depth: u8) -> Result<Object> {
        for pack in &self.packs {
            if pack.len() != oid.len() {
                continue;
            }
            let stem = format!("objects/pack/pack-{pack}");
            if let Some(pos) = offset(self.file(&format!("{stem}.idx"))?, oid)? {
                let mut file = self.file(&format!("{stem}.pack"))?;
                if !matches!(
                    &bytes::<8>(&mut file)?,
                    b"PACK\0\0\0\x02" | b"PACK\0\0\0\x03"
                ) {
                    return Err(Unavailable);
                }
                return self.entry(&mut file, pos, oid.len() / 2, limit, depth);
            }
        }
        Err(Missing)
    }

    fn entry(
        &mut self,
        file: &mut File,
        pos: u64,
        width: usize,
        limit: usize,
        depth: u8,
    ) -> Result<Object> {
        if depth > 64 {
            return Err(Limit);
        }
        if pos < 12 {
            return Err(Unavailable);
        }
        seek(file, pos)?;
        let header = byte(file)?;
        let n = size(file, header, 4)?;
        let kind = match (header >> 4) & 7 {
            1 => "commit",
            2 => "tree",
            3 => "blob",
            delta @ (6 | 7) => {
                if n > MAX_BLOB {
                    return Err(Limit);
                }
                let base = if delta == 6 {
                    let mut b = byte(file)?;
                    let mut back = u64::from(b & 127);
                    while b & 128 != 0 {
                        b = byte(file)?;
                        back = back
                            .checked_add(1)
                            .and_then(|x| x.checked_mul(128))
                            .ok_or(Limit)?
                            | u64::from(b & 127);
                    }
                    let resume = file.stream_position().map_err(|_| Unavailable)?;
                    let base = self.entry(
                        file,
                        pos.checked_sub(back).ok_or(Unavailable)?,
                        width,
                        MAX_BLOB,
                        depth + 1,
                    )?;
                    seek(file, resume)?;
                    base
                } else {
                    let mut id = vec![0; width];
                    file.read_exact(&mut id).map_err(|_| Unavailable)?;
                    self.object(&hex(&id), MAX_BLOB, depth + 1)?
                };
                let instructions = self.inflate(&mut decoder(file), n, MAX_BLOB)?;
                return self.apply(base, &instructions, limit);
            }
            _ => return Err(Unavailable),
        };
        Ok(Object {
            kind,
            bytes: self.inflate(&mut decoder(file), n, limit)?,
        })
    }

    fn apply(&mut self, base: Object, mut delta: &[u8], limit: usize) -> Result<Object> {
        let first = byte(&mut delta)?;
        if size(&mut delta, first, 7)? != base.bytes.len() {
            return Err(Unavailable);
        }
        let first = byte(&mut delta)?;
        let result = size(&mut delta, first, 7)?;
        self.charge(result, limit)?;
        let mut out = Vec::with_capacity(result);
        while !delta.is_empty() {
            let op = byte(&mut delta)?;
            let part = if op & 128 == 0 {
                if op == 0 {
                    return Err(Unavailable);
                }
                let (data, tail) = delta.split_at_checked(op.into()).ok_or(Unavailable)?;
                delta = tail;
                data
            } else {
                let mut args = [0; 8];
                for (i, b) in args[..7].iter_mut().enumerate() {
                    if op & (1 << i) != 0 {
                        *b = byte(&mut delta)?;
                    }
                }
                let start = u32::from_le_bytes(args[..4].try_into().unwrap()) as usize;
                let mut count = u32::from_le_bytes(args[4..].try_into().unwrap()) as usize;
                if count == 0 {
                    count = 65536;
                }
                base.bytes
                    .get(start..)
                    .and_then(|b| b.get(..count))
                    .ok_or(Unavailable)?
            };
            if part.len() > result - out.len() {
                return Err(Unavailable);
            }
            out.extend_from_slice(part);
        }
        if out.len() != result {
            return Err(Unavailable);
        }
        Ok(Object {
            kind: base.kind,
            bytes: out,
        })
    }
}

fn decoder(file: &mut File) -> impl Read + '_ {
    ZlibDecoder::new(BufReader::new(file.take(2 * MAX_BLOB as u64)))
}
