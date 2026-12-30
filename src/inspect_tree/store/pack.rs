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

fn seek(file: &mut impl Seek, pos: u64) -> Result<()> {
    file.seek(SeekFrom::Start(pos)).map_err(|_| Unavailable)?;
    Ok(())
}

// Git sorts raw IDs in the same order as their fixed-width lowercase hex.
fn pack_key<'a>(oid: &str, buf: &'a mut [u8; 32]) -> Result<&'a [u8]> {
    if !valid_oid(oid) {
        return Err(Unavailable);
    }
    let key = &mut buf[..oid.len() / 2];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&oid[2 * i..2 * i + 2], 16).map_err(|_| Unavailable)?;
    }
    Ok(key)
}

const IDS: u64 = 8 + 256 * 4;

pub(super) struct Index {
    file: File,
    count: u64,
    large_offsets: u64,
}

impl Index {
    fn open(mut file: File, width: u64) -> Result<Self> {
        if bytes::<8>(&mut file)? != *b"\xfftOc\0\0\0\x02" {
            return Err(Unavailable);
        }
        seek(&mut file, IDS - 4)?;
        let count = u32::from_be_bytes(bytes(&mut file)?) as u64;
        // Exclude the pack and index digests from the 64-bit offset table.
        let fixed = IDS + count * (width + 8) + 2 * width;
        let len = file.metadata().map_err(|_| Unavailable)?.len();
        let extra = len.checked_sub(fixed).ok_or(Unavailable)?;
        if extra % 8 != 0 || extra / 8 > count {
            return Err(Unavailable);
        }
        Ok(Self {
            file,
            count,
            large_offsets: extra / 8,
        })
    }

    fn offset(&mut self, oid: &[u8]) -> Result<Option<u64>> {
        let width = oid.len() as u64;
        let count = self.count;
        let index = &mut self.file;
        let offsets = IDS + count * (width + 4);
        let (mut lo, mut hi) = (0, count);
        let mut buf = [0; 32];
        let id = &mut buf[..oid.len()];
        while lo < hi {
            let mid = (lo + hi) / 2;
            seek(index, IDS + mid * width)?;
            index.read_exact(id).map_err(|_| Unavailable)?;
            match id[..].cmp(oid) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    seek(index, offsets + 4 * mid)?;
                    let pos = u32::from_be_bytes(bytes(index)?) as u64;
                    if pos < 1 << 31 {
                        return Ok(Some(pos));
                    }
                    let slot = pos - (1 << 31);
                    if slot >= self.large_offsets {
                        return Err(Unavailable);
                    }
                    seek(index, offsets + 4 * count + 8 * slot)?;
                    return Ok(Some(u64::from_be_bytes(bytes(index)?)));
                }
            }
        }
        Ok(None)
    }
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
    pub(super) fn list_packs(&mut self) -> Result<()> {
        let mut previous: std::collections::BTreeMap<_, _> = self.packs.drain(..).collect();
        let mut packs = Vec::new();
        if let Some(dir) = self.open_path("objects/pack", OFlags::DIRECTORY)? {
            for entry in rustix::fs::Dir::new(dir).map_err(|_| Unavailable)? {
                self.tick()?;
                let entry = entry.map_err(|_| Unavailable)?;
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .ok()
                    .and_then(|n| n.strip_prefix("pack-"))
                    .and_then(|s| s.strip_suffix(".idx"))
                    .filter(|id| valid_oid(id))
                else {
                    continue;
                };
                if packs.len() == 256 {
                    return Err(Limit);
                }
                packs.push((id.to_owned(), None));
            }
        }
        // Stable probe order across filesystems and repeated reads.
        packs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (id, cached) in packs.iter_mut().take(8) {
            *cached = previous.remove(id).flatten();
        }
        self.packs = packs;
        Ok(())
    }

    fn find_pack(&mut self, oid: &[u8]) -> Result<Option<(String, u64)>> {
        // Keep descriptors, not whole indexes. A refresh retains surviving
        // descriptors by immutable pack name and drops obsolete ones.
        for i in 0..self.packs.len() {
            if self.packs[i].0.len() != 2 * oid.len() {
                continue;
            }
            self.tick()?;
            // Retain only the first eight. Later probes borrow a single
            // transient descriptor, even for a 256-index pack directory.
            if self.packs[i].1.is_none() {
                self.packs[i].1 = self
                    .file(&format!("objects/pack/pack-{}.idx", self.packs[i].0))?
                    .map(|file| Index::open(file, oid.len() as u64))
                    .transpose()?;
            }
            let (_, Some(index)) = &mut self.packs[i] else {
                return Ok(None);
            };
            let pos = index.offset(oid)?;
            if i >= 8 {
                self.packs[i].1 = None;
            }
            if let Some(pos) = pos {
                let id = &self.packs[i].0;
                return Ok(Some((id.clone(), pos)));
            }
        }
        Ok(None)
    }

    pub(super) fn packed(&mut self, oid: &str, limit: usize, depth: u8) -> Result<Object> {
        let mut buf = [0; 32];
        let key = pack_key(oid, &mut buf)?;
        loop {
            if let Some((id, pos)) = self.find_pack(key)? {
                if let Some(file) = self.open_packs.get(&id).cloned() {
                    return self.entry(&mut &*file, pos, key.len(), limit, depth);
                }
                if self.open_packs.len() >= 12 {
                    #[cfg(test)]
                    crate::inspect_tree::tests::graphs::pause_read(
                        self.identity()[0],
                        self.packs.iter().filter(|(_, i)| i.is_some()).count(),
                        self.open_packs.len(),
                    );
                    return Err(Limit);
                }
                if let Some(mut file) = self.file(&format!("objects/pack/pack-{id}.pack"))? {
                    if !matches!(
                        &bytes::<8>(&mut file)?,
                        b"PACK\0\0\0\x02" | b"PACK\0\0\0\x03"
                    ) {
                        return Err(Unavailable);
                    }
                    let file = std::sync::Arc::new(file);
                    self.open_packs.insert(id.clone(), file.clone());
                    let result = self.entry(&mut &*file, pos, key.len(), limit, depth);
                    self.open_packs.remove(&id);
                    return result;
                }
            }
            if self.refreshed {
                return Err(Unavailable);
            }
            self.refreshed = true;
            self.list_packs()?;
        }
    }

    fn entry(
        &mut self,
        file: &mut &File,
        pos: u64,
        width: usize,
        limit: usize,
        depth: u8,
    ) -> Result<Object> {
        if depth > 64 {
            return Err(Limit);
        }
        self.tick()?;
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
                    // REF recursion may seek this same descriptor, even through
                    // another pack. Restore the delta stream before decoding.
                    let resume = file.stream_position().map_err(|_| Unavailable)?;
                    let base = self.object(&hex(&id), MAX_BLOB, depth + 1)?;
                    seek(file, resume)?;
                    base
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

fn decoder(file: &mut impl Read) -> impl Read + '_ {
    ZlibDecoder::new(BufReader::new(file.take(2 * MAX_BLOB as u64)))
}

#[test]
fn pack_keys_preserve_width_and_require_lowercase_hex() {
    let mut buf = [0; 32];
    for width in [20, 32] {
        let oid = "009a0fff".repeat(width / 4);
        assert_eq!(
            pack_key(&oid, &mut buf).unwrap(),
            [0, 0x9a, 15, 255].repeat(width / 4)
        );
        for bad in [
            oid.to_uppercase(),
            oid.replace('a', "g"),
            oid[1..].to_owned(),
            format!("{oid}00"),
        ] {
            assert!(matches!(pack_key(&bad, &mut buf), Err(Unavailable)));
        }
    }
}

#[test]
fn index_distinguishes_last_byte_at_both_edges() {
    use std::io::Write;

    for width in [20, 32] {
        let mut file = tempfile::tempfile().unwrap();
        seek(&mut file, IDS).unwrap();
        let mut key = vec![0; width];
        for last in [0x09, 0x0a, 0xff] {
            key[width - 1] = last;
            file.write_all(&key).unwrap();
        }
        file.write_all(&[0; 12]).unwrap(); // CRCs
        for pos in [12u32, 24, 1 << 31] {
            file.write_all(&pos.to_be_bytes()).unwrap();
        }
        let large = (1u64 << 32) + 12;
        file.write_all(&large.to_be_bytes()).unwrap();
        let mut index = Index {
            file,
            count: 3,
            large_offsets: 1,
        };
        for (last, expected) in [(0x09, Some(12)), (0xff, Some(large)), (0x0b, None)] {
            key[width - 1] = last;
            assert_eq!(index.offset(&key).unwrap(), expected);
        }
    }
}
