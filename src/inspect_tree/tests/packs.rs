//! Minimal v2 indexes for one selected object. Unused checksums and CRCs
//! are placeholders. Real Git-generated packs are checked in the parent.
use super::*;
use flate2::{Compression, write::ZlibEncoder};
use ring::digest;

fn oid(blob: &[u8]) -> Vec<u8> {
    let mut h = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    h.update(format!("blob {}\0", blob.len()).as_bytes());
    h.update(blob);
    h.finish().as_ref().to_vec()
}

pub(super) fn index(id: &[u8], pos: u64) -> Vec<u8> {
    let mut idx = b"\xfftOc\0\0\0\x02".to_vec();
    for i in 0..=255u8 {
        idx.extend(u32::from(i >= id[0]).to_be_bytes());
    }
    idx.extend(id);
    idx.extend([0; 4]);
    idx.extend((1u32 << 31).to_be_bytes());
    idx.extend(pos.to_be_bytes());
    idx.extend([0; 40]);
    idx
}

pub(super) fn append(pack: &mut Vec<u8>, kind: u8, base: &[u8], data: &[u8]) {
    assert!(data.len() < 16);
    pack.push((kind << 4) | data.len() as u8);
    pack.extend(base);
    let mut encoder = ZlibEncoder::new(pack, Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap();
}

pub(super) fn header(count: u32) -> Vec<u8> {
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend(count.to_be_bytes());
    pack
}

struct Pack {
    repo: Repo,
    idx: PathBuf,
    pack: PathBuf,
    target: String,
}

impl Pack {
    fn new() -> Self {
        let repo = Repo::new("sha1");
        let stem = repo
            .dir
            .path()
            .join(format!(".git/objects/pack/pack-{}", "1".repeat(40)));
        let idx = stem.with_extension("idx");
        let pack = stem.with_extension("pack");
        let target = store::hex(&oid(b"abc"));
        fs::write(&idx, index(&oid(b"abc"), 12)).unwrap();
        Self {
            repo,
            idx,
            pack,
            target,
        }
    }

    fn open(&self) -> Store {
        self.repo.access().open("repo").unwrap()
    }

    fn read(&self) -> Result<Vec<u8>> {
        self.open().blob(&self.target, MAX_BLOB)
    }

    fn reference(&self, delta: &[u8]) -> Vec<u8> {
        let mut pack = header(1);
        // Reference the fixture's loose five-byte d/a.
        append(&mut pack, 7, &oid(&[0, 255, 231, 140, 171]), delta);
        pack
    }
}

#[test]
fn ref_delta_and_large_offset_table() {
    let f = Pack::new();
    let mut pack = f.reference(b"\x05\x03\x03abc");
    fs::write(&f.pack, &pack).unwrap();
    assert_eq!(f.read().unwrap(), b"abc");
    assert!(matches!(f.open().blob(&f.target, 2), Err(Limit)));
    for pos in [0, 11, (1u64 << 32) + 12, u64::MAX] {
        fs::write(&f.idx, index(&oid(b"abc"), pos)).unwrap();
        assert!(matches!(f.read(), Err(Unavailable)));
    }
    let idx = index(&oid(b"abc"), 12);
    fs::write(&f.idx, &idx[..idx.len() - 41]).unwrap();
    assert!(matches!(f.read(), Err(Unavailable)));
    // A table slot in the checksum trailer must fail even when its bytes
    // would otherwise be a valid offset into this pack.
    let mut trailer = idx.clone();
    let end = idx.len() - 40;
    trailer[end - 9] = 1;
    trailer[end..end + 8].copy_from_slice(&12u64.to_be_bytes());
    fs::write(&f.idx, trailer).unwrap();
    assert!(matches!(f.read(), Err(Unavailable)));
    fs::write(&f.idx, idx).unwrap();
    pack[13..33].fill(0);
    fs::write(&f.pack, &pack).unwrap();
    assert!(matches!(f.read(), Err(Unavailable)));
    pack[13..33].copy_from_slice(&oid(b"abc"));
    fs::write(&f.pack, &pack).unwrap();
    assert!(matches!(f.read(), Err(Limit))); // self-reference
}

#[test]
fn delta_instruction_rejections() {
    let f = Pack::new();
    for delta in [
        &[][..],
        &[128],
        &[4, 3, 3, 97, 98, 99], // base size
        &[5],
        &[5, 128], // result size
        &[5, 3, 0],
        &[5, 3, 3, 97],   // zero opcode, short insert
        &[5, 3, 0x91, 1], // missing copy length
        &[5, 3, 0x91, 6, 1],
        &[5, 3, 0x91, 4, 2],
        &[5, 3, 0x80], // copy bounds and implicit 65536
        &[5, 2, 3, 97, 98, 99],
        &[5, 4, 3, 97, 98, 99], // output too long or short
    ] {
        fs::write(&f.pack, f.reference(delta)).unwrap();
        assert!(matches!(f.read(), Err(Unavailable)), "{delta:?}");
    }
    for delta in [
        &[128, 128, 128, 128, 1][..],
        &[5, 128, 128, 128, 128, 1],
        &[5, 129, 128, 128, 2],
    ] {
        fs::write(&f.pack, f.reference(delta)).unwrap();
        assert!(matches!(f.read(), Err(Limit)), "{delta:?}");
    }
}

#[test]
fn ofs_delta_depth_boundary_and_invalid_back_reference() {
    let f = Pack::new();
    for depth in [64, 65] {
        let mut pack = header(depth + 1);
        let mut pos = pack.len();
        append(&mut pack, 3, &[], b"abc");
        for _ in 0..depth {
            let back = pack.len() - pos;
            pos = pack.len();
            append(&mut pack, 6, &[back as u8], &[3, 3, 0x90, 3]);
        }
        fs::write(&f.pack, pack).unwrap();
        fs::write(&f.idx, index(&oid(b"abc"), pos as u64)).unwrap();
        if depth == 64 {
            assert_eq!(f.read().unwrap(), b"abc");
        } else {
            assert!(matches!(f.read(), Err(Limit)));
        }
    }
    fs::write(&f.idx, index(&oid(b"abc"), 12)).unwrap();
    let mut pack = header(1);
    append(&mut pack, 6, &[13], &[3, 3, 0x90, 3]);
    fs::write(&f.pack, pack).unwrap();
    assert!(matches!(f.read(), Err(Unavailable)));
}

#[test]
fn deterministic_pack_and_index_mutations() {
    let f = Pack::new();
    fs::write(&f.pack, f.reference(b"\x05\x03\x03abc")).unwrap();
    for path in [&f.idx, &f.pack] {
        let original = fs::read(path).unwrap();
        // Cover the header, count, ID, offsets and compressed stream.
        for i in (0..original.len()).filter(|&i| !(8..1028).contains(&i) || path == &f.pack) {
            for mask in [1, 128] {
                let mut data = original.clone();
                data[i] ^= mask;
                fs::write(path, data).unwrap();
                match f.read() {
                    Ok(bytes) => assert_eq!(bytes, b"abc"),
                    Err(Unavailable | Limit) => (),
                    other => panic!("{path:?} byte {i}: {other:?}"),
                }
            }
        }
        fs::write(path, original).unwrap();
    }
}

#[test]
fn pack_rotation_retries_and_cached_indexes_survive_unlink() {
    let f = Pack::new();
    fs::write(&f.pack, f.reference(b"\x05\x03\x03abc")).unwrap();
    let mut store = f.open();
    let new = f.pack.with_file_name(format!("pack-{}", "2".repeat(40)));
    let idx = new.with_extension("idx");
    let pack = new.with_extension("pack");
    fs::rename(&f.idx, &idx).unwrap();
    fs::rename(&f.pack, &pack).unwrap();
    assert_eq!(store.blob(&f.target, 3).unwrap(), b"abc");
    let mut before = f.open();
    fs::remove_file(&idx).unwrap();
    assert!(matches!(before.blob(&f.target, 3), Err(Unavailable)));
    // The existing request already opened this inode.
    assert_eq!(store.blob(&f.target, 3).unwrap(), b"abc");
    fs::write(idx, index(&oid(b"abc"), 12)).unwrap();
    let mut before = f.open();
    fs::remove_file(pack).unwrap();
    assert!(matches!(before.blob(&f.target, 3), Err(Unavailable)));
}

#[test]
fn deep_same_pack_ref_chain_reuses_descriptor() {
    let mut f = Pack::new();
    let mut pack = header(51);
    let mut entries = BTreeMap::new();
    entries.insert(oid(&[0]), 12u32);
    append(&mut pack, 3, &[], &[0]);
    for n in 1..=50u8 {
        entries.insert(oid(&[n]), pack.len() as u32);
        append(&mut pack, 7, &oid(&[n - 1]), &[1, 1, 1, n]);
    }
    let mut idx = b"\xfftOc\0\0\0\x02".to_vec();
    for n in 0..=255 {
        idx.extend((entries.keys().filter(|k| k[0] <= n).count() as u32).to_be_bytes());
    }
    for id in entries.keys() {
        idx.extend(id);
    }
    idx.extend(vec![0; entries.len() * 4]);
    for pos in entries.values() {
        idx.extend(pos.to_be_bytes());
    }
    idx.extend([0; 40]);
    fs::write(&f.pack, pack).unwrap();
    fs::write(&f.idx, idx).unwrap();
    f.target = store::hex(&oid(&[50]));
    assert_eq!(f.read().unwrap(), [50]);
}
