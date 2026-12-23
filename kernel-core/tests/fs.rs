//! Host property proofs for the filesystem namespace (REQ-FS-001, ADR-035).
//!
//! The VM suite (`kernel_core::fs::selftest_on`) proves the named behaviors on every CPU target and,
//! on aarch64, over the real virtio-blk driver. This file proves what a boot log cannot: the crash
//! sweep at **every** prefix of a mutation, and a deterministic op campaign that re-checks the
//! whole-namespace structural invariants after every single operation.
extern crate alloc;

use kernel_core::fs::{
    DirEntry, Dropped, FaultDevice, Filesystem, FsError, FsckSummary, Problem, Repair, SlotSet,
    BITMAP_BLOCK, DIR_BLOCK, ERASE_PER_COMMIT, FILE_DATA_START, LAST_SLOT, MAX_DIR_BLOCKS,
    MAX_FILES, MAX_FILE_BYTES, MAX_NAME,
};
use kernel_core::storage::{BlockDevice, MemBlockDevice, StorageError, BLOCK_SIZE};

/// A formatted device with `blocks` data blocks.
fn fresh(blocks: usize) -> MemBlockDevice {
    let mut dev = MemBlockDevice::new(FILE_DATA_START + blocks);
    Filesystem::format(&mut dev).expect("format");
    dev
}

fn body(seed: u8, len: usize) -> alloc::vec::Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Every structural invariant of a mounted namespace, checked from the device alone.
fn assert_structurally_sound(dev: &mut MemBlockDevice) -> alloc::vec::Vec<DirEntry> {
    let fs = Filesystem::mount(dev).expect("mount");
    let entries = fs.list(dev).expect("list");

    for (i, a) in entries.iter().enumerate() {
        for b in entries.iter().skip(i + 1) {
            assert_ne!(a.name, b.name, "two entries share a name");
        }
    }
    for (i, a) in entries.iter().enumerate() {
        assert!(a.start >= FILE_DATA_START, "extent below the data area");
        assert!(
            a.start + a.blocks() <= dev.num_blocks(),
            "extent off the device"
        );
        for b in entries.iter().skip(i + 1) {
            let disjoint = a.start + a.blocks() <= b.start || b.start + b.blocks() <= a.start;
            assert!(disjoint, "two objects share a data block");
        }
    }
    // The further directory blocks are spoken for too (ADR-329).
    let held: usize = entries.iter().map(|e| e.blocks()).sum::<usize>() + pointers(dev).len();
    let capacity = dev.num_blocks() - FILE_DATA_START;
    assert_eq!(
        fs.free_blocks(dev).expect("free"),
        capacity - held,
        "bitmap and directory disagree on allocation"
    );
    entries
}

#[test]
fn a_create_is_all_or_nothing_at_every_crash_point() {
    // For EVERY prefix of the device mutations a create performs, recovery must yield either the
    // namespace as it was or the namespace with the whole object — never anything between.
    for nblocks in [0usize, 1, 2, 5] {
        let mut base = fresh(64);
        let mut fs = Filesystem::mount(&mut base).expect("mount");
        fs.create(&mut base, "keep", &body(7, 100)).expect("keep");
        let pre = assert_structurally_sound(&mut base);
        let snap = base.snapshot();
        let payload = body(3, nblocks * BLOCK_SIZE);

        // journal writes + flush + record + flush + home writes + flush, plus one past the end so the
        // "no fault at all" case is swept too.
        let total = 2 * (nblocks + 2) + 3;
        for allow in 0..=total {
            base.restore(&snap);
            let mut fs_run = Filesystem::mount(&mut base).expect("remount");
            {
                let mut faulty = FaultDevice::new(&mut base, allow);
                let _ = fs_run.create(&mut faulty, "torn", &payload);
            }
            let after = assert_structurally_sound(&mut base);
            let fs_after = Filesystem::mount(&mut base).expect("mount after");
            match after.len() {
                1 => assert_eq!(
                    after, pre,
                    "rolled back to a DIFFERENT namespace (allow={allow})"
                ),
                2 => {
                    let got = fs_after.read(&base, "torn").expect("torn readable");
                    assert_eq!(got, payload, "committed a TORN body (allow={allow})");
                }
                n => panic!("crash left {n} entries (allow={allow})"),
            }
            assert_eq!(
                fs_after.read(&base, "keep").expect("keep survives"),
                body(7, 100),
                "an unrelated object was collateral damage (allow={allow})"
            );
        }
    }
}

#[test]
fn a_remove_is_all_or_nothing_at_every_crash_point() {
    let mut base = fresh(64);
    let mut fs = Filesystem::mount(&mut base).expect("mount");
    let doomed = body(9, 2 * BLOCK_SIZE + 5);
    fs.create(&mut base, "keep", &body(7, 100)).expect("keep");
    fs.create(&mut base, "doomed", &doomed).expect("doomed");
    let snap = base.snapshot();
    let total = 2 * (3 + 2) + 3;

    for allow in 0..=total {
        base.restore(&snap);
        let mut fs_run = Filesystem::mount(&mut base).expect("remount");
        {
            let mut faulty = FaultDevice::new(&mut base, allow);
            let _ = fs_run.remove(&mut faulty, "doomed");
        }
        let after = assert_structurally_sound(&mut base);
        let fs_after = Filesystem::mount(&mut base).expect("mount after");
        if after.iter().any(|e| e.name == "doomed") {
            // Rolled back: the object is intact, bytes and all.
            assert_eq!(
                fs_after.read(&base, "doomed").expect("doomed intact"),
                doomed,
                "rollback left a MUTILATED object (allow={allow})"
            );
        } else {
            assert_eq!(
                fs_after.read(&base, "doomed"),
                Err(FsError::NotFound),
                "half-removed (allow={allow})"
            );
        }
        assert_eq!(
            fs_after.read(&base, "keep").expect("keep survives"),
            body(7, 100)
        );
    }
}

#[test]
fn a_completed_remove_leaves_no_byte_of_the_object_behind() {
    let mut dev = fresh(64);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    let secret = alloc::vec![0xC3u8; 3 * BLOCK_SIZE];
    fs.create(&mut dev, "secret", &secret).expect("create");
    let e = fs.stat(&dev, "secret").expect("stat");
    fs.remove(&mut dev, "secret").expect("remove");
    for i in 0..e.blocks() {
        let mut blk = [0u8; BLOCK_SIZE];
        dev.read_block(e.start + i, &mut blk).expect("read");
        assert!(
            blk.iter().all(|&b| b == 0),
            "a freed block still carries the object's bytes"
        );
    }
}

#[test]
fn every_refusal_is_a_no_op() {
    let mut dev = fresh(8);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    fs.create(&mut dev, "one", &body(1, 10)).expect("one");
    let before = assert_structurally_sound(&mut dev);

    let long = "x".repeat(41);
    let refusals: alloc::vec::Vec<(&str, FsError)> = alloc::vec![
        ("one", FsError::Exists),
        ("", FsError::BadName),
        ("a/b", FsError::BadName),
        (long.as_str(), FsError::BadName),
    ];
    for (name, want) in refusals {
        assert_eq!(
            fs.create(&mut dev, name, b"data"),
            Err(want),
            "name={name:?}"
        );
        assert_eq!(
            assert_structurally_sound(&mut dev),
            before,
            "refusal mutated the namespace"
        );
    }
    assert_eq!(
        fs.create(&mut dev, "huge", &alloc::vec![0u8; MAX_FILE_BYTES + 1]),
        Err(FsError::TooLarge)
    );
    assert_eq!(
        fs.create(&mut dev, "wide", &alloc::vec![0u8; 8 * BLOCK_SIZE]),
        Err(FsError::NoSpace)
    );
    assert_eq!(fs.remove(&mut dev, "absent"), Err(FsError::NotFound));
    assert_eq!(assert_structurally_sound(&mut dev), before);
}

#[test]
fn the_directory_fills_up_and_refuses_rather_than_overwriting() {
    let mut dev = fresh(MAX_FILES + 4);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    for i in 0..MAX_FILES {
        let name = alloc::format!("f{i}");
        fs.create(&mut dev, &name, &body(i as u8, 1))
            .expect("create");
    }
    assert_eq!(fs.list(&dev).expect("list").len(), MAX_FILES);
    assert_eq!(fs.create(&mut dev, "one-more", b"x"), Err(FsError::NoSpace));
    for i in 0..MAX_FILES {
        let name = alloc::format!("f{i}");
        assert_eq!(fs.read(&dev, &name).expect("read"), body(i as u8, 1));
    }
    assert_structurally_sound(&mut dev);
}

#[test]
fn a_deterministic_op_campaign_never_breaks_a_structural_invariant() {
    // 4 000 create/remove/read operations against a model of what should be there. The structural
    // invariants are re-checked from the device after EVERY op, so the first divergence is caught at
    // the op that caused it rather than at the end.
    let mut dev = fresh(96);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    let mut model: alloc::vec::Vec<(alloc::string::String, alloc::vec::Vec<u8>)> = alloc::vec![];
    let mut rng: u64 = 0x243F_6A88_85A3_08D3;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    for step in 0..4000u32 {
        let r = next();
        let name = alloc::format!("obj{}", r % 24);
        match r % 10 {
            0..=4 => {
                let len = ((r >> 8) % 5) as usize * BLOCK_SIZE + ((r >> 16) % 900) as usize;
                let data = body((r >> 24) as u8, len);
                match fs.create(&mut dev, &name, &data) {
                    Ok(()) => {
                        assert!(
                            !model.iter().any(|(n, _)| *n == name),
                            "step {step}: created a duplicate the model already had"
                        );
                        model.push((name.clone(), data));
                    }
                    Err(FsError::Exists) => assert!(
                        model.iter().any(|(n, _)| *n == name),
                        "step {step}: refused a name the model does not have"
                    ),
                    Err(FsError::NoSpace) => {} // legitimate: fragmentation or a full directory
                    Err(e) => panic!("step {step}: unexpected create error {e:?}"),
                }
            }
            5..=7 => match fs.remove(&mut dev, &name) {
                Ok(()) => {
                    let had = model.iter().position(|(n, _)| *n == name);
                    assert!(had.is_some(), "step {step}: removed a name the model lacks");
                    model.remove(had.expect("checked"));
                }
                Err(FsError::NotFound) => assert!(
                    !model.iter().any(|(n, _)| *n == name),
                    "step {step}: NotFound for a name the model has"
                ),
                Err(e) => panic!("step {step}: unexpected remove error {e:?}"),
            },
            _ => {
                let got = fs.read(&dev, &name);
                match model.iter().find(|(n, _)| *n == name) {
                    Some((_, want)) => assert_eq!(
                        got.as_deref(),
                        Ok(&want[..]),
                        "step {step}: contents diverged from the model"
                    ),
                    None => assert_eq!(got, Err(FsError::NotFound), "step {step}"),
                }
            }
        }

        let entries = assert_structurally_sound(&mut dev);
        assert_eq!(
            entries.len(),
            model.len(),
            "step {step}: entry count diverged from the model"
        );
    }

    // Everything the model still holds survives a final remount, byte for byte.
    let fs2 = Filesystem::mount(&mut dev).expect("final mount");
    for (name, want) in &model {
        assert_eq!(fs2.read(&dev, name).expect("read"), *want);
    }
}

#[test]
fn a_replace_is_all_or_nothing_at_every_crash_point_and_never_loses_the_name() {
    // The reason `replace` exists: "remove then create" is two transactions, so a crash between them
    // leaves the NAME GONE — data loss where the object was merely being updated. At EVERY prefix of a
    // replace, the name must be present with either the old contents or the new ones.
    for (old_len, new_len) in [
        (100usize, 100usize),      // same size: the extent is reused in place
        (100, 3 * BLOCK_SIZE + 7), // grows: a new extent, old blocks erased in the same txn
        (3 * BLOCK_SIZE + 7, 50),  // shrinks: tail blocks erased and freed
        (0, BLOCK_SIZE),           // from empty
        (BLOCK_SIZE, 0),           // to empty
    ] {
        let mut base = fresh(64);
        let mut fs = Filesystem::mount(&mut base).expect("mount");
        let old = body(11, old_len);
        let new = body(23, new_len);
        fs.create(&mut base, "keep", &body(7, 100)).expect("keep");
        fs.create(&mut base, "obj", &old).expect("create");
        let snap = base.snapshot();

        let total = 2 * (old_len.div_ceil(BLOCK_SIZE) + new_len.div_ceil(BLOCK_SIZE) + 2) + 3;
        for allow in 0..=total {
            base.restore(&snap);
            let mut fs_run = Filesystem::mount(&mut base).expect("remount");
            {
                let mut faulty = FaultDevice::new(&mut base, allow);
                let _ = fs_run.replace(&mut faulty, "obj", &new);
            }
            let entries = assert_structurally_sound(&mut base);
            assert!(
                entries.iter().any(|e| e.name == "obj"),
                "the name DISAPPEARED at allow={allow} ({old_len} -> {new_len}) — a replace must never lose it"
            );
            let fs_after = Filesystem::mount(&mut base).expect("mount after");
            let got = fs_after.read(&base, "obj").expect("obj readable");
            assert!(
                got == old || got == new,
                "replace left a MIXTURE at allow={allow} ({old_len} -> {new_len}): {} bytes",
                got.len()
            );
            assert_eq!(
                fs_after.read(&base, "keep").expect("keep survives"),
                body(7, 100)
            );
        }
    }
}

#[test]
fn a_replace_that_grows_beyond_one_transaction_is_refused_and_keeps_the_old_contents() {
    let mut dev = fresh(96);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    // An object of half the transaction bound can be created, but REPLACED only by something small
    // enough that both extents fit one transaction — the tighter bound `replace` documents.
    let big = body(5, 40 * BLOCK_SIZE);
    fs.create(&mut dev, "big", &big).expect("create");
    let too_big = body(6, 40 * BLOCK_SIZE);
    assert_eq!(
        fs.replace(&mut dev, "big", &too_big),
        Err(FsError::TooLarge),
        "old + new + 2 exceeds the journal bound and must be refused"
    );
    assert_eq!(
        fs.read(&dev, "big").expect("still there"),
        big,
        "a refused replace must leave the old contents untouched"
    );
    assert_structurally_sound(&mut dev);
}

#[test]
fn replacing_an_absent_name_creates_it() {
    let mut dev = fresh(32);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    let data = body(3, 200);
    fs.replace(&mut dev, "fresh", &data)
        .expect("replace creates");
    assert_eq!(fs.read(&dev, "fresh").expect("read"), data);
    assert_structurally_sound(&mut dev);
}

#[test]
fn a_replace_whose_new_extent_overlaps_the_old_at_a_shifted_start_writes_each_block_once() {
    // The five-transition sweep covers extents that are identical or fully disjoint. This is the third
    // case: a hole BELOW the object, so first-fit places the new extent shifted but overlapping. A block
    // then belongs to the old extent and to the new one at a DIFFERENT index — and must appear exactly
    // once in the transaction (a duplicated home index would be written twice and would mis-count the
    // transaction bound).
    let mut dev = fresh(24);
    let mut fs = Filesystem::mount(&mut dev).expect("mount");
    // Lay out: [hole (2 blk)][obj (4 blk)] by creating and removing a 2-block filler first.
    fs.create(&mut dev, "filler", &body(1, 2 * BLOCK_SIZE))
        .expect("filler");
    let obj = body(2, 4 * BLOCK_SIZE);
    fs.create(&mut dev, "obj", &obj).expect("obj");
    let before = fs.stat(&dev, "obj").expect("stat").start;
    fs.remove(&mut dev, "filler").expect("remove filler");

    // Same size: first-fit now starts in the hole, so the new extent overlaps the old one shifted by 2.
    let next = body(3, 4 * BLOCK_SIZE);
    fs.replace(&mut dev, "obj", &next).expect("replace");
    let after = fs.stat(&dev, "obj").expect("stat").start;
    assert!(
        after < before && after + 4 > before,
        "expected a SHIFTED, overlapping extent (old start {before}, new start {after})"
    );
    assert_eq!(fs.read(&dev, "obj").expect("read"), next);
    let entries = assert_structurally_sound(&mut dev);
    assert_eq!(entries.len(), 1);

    // And the shifted-overlap case is crash-atomic too, at every prefix.
    let snap = dev.snapshot();
    let again = body(4, 4 * BLOCK_SIZE);
    for allow in 0..=2 * (4 + 4 + 2) + 3 {
        dev.restore(&snap);
        let mut fs_run = Filesystem::mount(&mut dev).expect("remount");
        {
            let mut faulty = FaultDevice::new(&mut dev, allow);
            let _ = fs_run.replace(&mut faulty, "obj", &again);
        }
        let entries = assert_structurally_sound(&mut dev);
        assert!(
            entries.iter().any(|e| e.name == "obj"),
            "name lost at allow={allow}"
        );
        let fs_after = Filesystem::mount(&mut dev).expect("mount after");
        let got = fs_after.read(&dev, "obj").expect("readable");
        assert!(got == next || got == again, "mixture at allow={allow}");
    }
}

/// `read_into` (ADR-207) returns exactly what `read` does, reports the full length when the buffer
/// is shorter, and refuses what `read` refuses.
#[test]
fn read_into_matches_read_and_reports_truncation() {
    let mut dev = kernel_core::storage::MemBlockDevice::new(kernel_core::fs::FILE_DATA_START + 64);
    kernel_core::fs::Filesystem::format(&mut dev).unwrap();
    let mut fs = kernel_core::fs::Filesystem::mount(&mut dev).unwrap();
    let big: Vec<u8> = (0..9000u32).map(|i| (i * 7) as u8).collect();
    fs.create(&mut dev, "big", &big).unwrap();
    fs.create(&mut dev, "small", b"note").unwrap();

    let mut out = vec![0u8; 16_384];
    assert_eq!(fs.read_into(&dev, "big", &mut out), Ok(9000));
    assert_eq!(&out[..9000], &big[..]);
    let mut short = [0u8; 100];
    assert_eq!(
        fs.read_into(&dev, "big", &mut short),
        Ok(9000),
        "full length reported"
    );
    assert_eq!(&short[..], &big[..100]);
    let mut exact = [0u8; 4];
    assert_eq!(fs.read_into(&dev, "small", &mut exact), Ok(4));
    assert_eq!(&exact, b"note");
    assert_eq!(
        fs.read_into(&dev, "nosuch", &mut exact),
        Err(kernel_core::fs::FsError::NotFound)
    );
    assert_eq!(
        fs.read_into(&dev, "", &mut exact),
        Err(kernel_core::fs::FsError::BadName)
    );
    assert_eq!(fs.read(&dev, "big").unwrap(), big);
}

/// Flip `mask` in one byte of a block, as a disk that returns wrong bytes later would.
fn flip(dev: &mut MemBlockDevice, block: usize, byte: usize, mask: u8) {
    let mut b = [0u8; BLOCK_SIZE];
    dev.read_block(block, &mut b).unwrap();
    b[byte] ^= mask;
    dev.write_block(block, &b).unwrap();
}

fn problems(fs: &Filesystem, dev: &MemBlockDevice) -> (FsckSummary, Vec<Problem>) {
    let mut seen = Vec::new();
    let sum = fs.fsck(dev, |p| seen.push(p)).unwrap();
    assert_eq!(sum.problems, seen.len());
    (sum, seen)
}

/// Two objects in slots 1 and 2: `big` (two blocks, partial tail) and `two`.
fn checked_pair() -> (MemBlockDevice, Filesystem) {
    let mut dev = fresh(64);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "big", &vec![7u8; BLOCK_SIZE + 100])
        .unwrap();
    fs.create(&mut dev, "two", b"second").unwrap();
    (dev, fs)
}

const SLOT_BYTES: usize = 64;

#[test]
fn a_flipped_data_bit_is_refused_by_name_on_every_read_path() {
    let (mut dev, fs) = checked_pair();
    let e = fs.stat(&dev, "big").unwrap();
    // The last byte of the object, in its second block.
    flip(&mut dev, e.start + 1, 99, 0x01);
    let damaged = FsError::Damaged("big".into());
    assert_eq!(fs.read(&dev, "big"), Err(damaged));
    // A buffer that stops before the damaged byte is refused too, and keeps nothing.
    let mut short = [0xEEu8; 16];
    assert_eq!(fs.read_into(&dev, "big", &mut short), Err(damaged));
    assert_eq!(short, [0u8; 16]);
    assert_eq!(fs.read(&dev, "two").as_deref(), Ok(&b"second"[..]));
    assert_eq!(problems(&fs, &dev).1, [Problem::Damaged("big".into())]);
}

#[test]
fn a_flipped_entry_bit_is_found() {
    // Name ("big" becomes "cig"), length, checksum, and the flag that says there is a checksum.
    for (byte, mask, name) in [
        (0, 0x01, "cig"),
        (48, 0x01, "big"),
        (60, 0x10, "big"),
        (56, 0x02, "big"),
    ] {
        let (mut dev, fs) = checked_pair();
        flip(&mut dev, DIR_BLOCK, SLOT_BYTES + byte, mask);
        assert_eq!(
            fs.read(&dev, name),
            Err(FsError::Damaged(name.into())),
            "byte {byte}"
        );
        assert!(
            problems(&fs, &dev)
                .1
                .contains(&Problem::Damaged(name.into())),
            "byte {byte}"
        );
    }
    // A start that leaves the data area, including one that would overflow the arithmetic.
    let (mut dev, mut fs) = checked_pair();
    flip(&mut dev, DIR_BLOCK, SLOT_BYTES + 47, 0xFF);
    assert_eq!(fs.read(&dev, "big"), Err(FsError::Corrupt));
    assert_eq!(fs.remove(&mut dev, "big"), Err(FsError::Corrupt));
    assert_eq!(problems(&fs, &dev).1[0], Problem::Extent("big".into()));
    // The flag that says the slot is live: the object is gone and its blocks belong to nobody.
    let (mut dev, fs) = checked_pair();
    let e = fs.stat(&dev, "big").unwrap();
    flip(&mut dev, DIR_BLOCK, SLOT_BYTES + 56, 0x01);
    assert_eq!(
        problems(&fs, &dev).1,
        [
            Problem::Residue { slot: 1 },
            Problem::Leaked {
                first: e.start,
                last: e.start + 1
            }
        ]
    );
}

#[test]
fn fsck_compares_the_bitmap_and_the_extents_both_ways() {
    let (mut dev, fs) = checked_pair();
    assert_eq!(
        problems(&fs, &dev),
        (
            FsckSummary {
                objects: 2,
                unchecked: 0,
                problems: 0,
                damaged: SlotSet::default()
            },
            Vec::new()
        )
    );
    // Data block 0 belongs to `big`; data block 40 to nobody.
    flip(&mut dev, BITMAP_BLOCK, 0, 0x01);
    flip(&mut dev, BITMAP_BLOCK, 5, 0x01);
    assert_eq!(
        problems(&fs, &dev).1,
        [
            Problem::Unallocated("big".into()),
            Problem::Leaked {
                first: FILE_DATA_START + 40,
                last: FILE_DATA_START + 40
            }
        ]
    );
    // `two`'s start moved onto `big`, and its name onto `big`'s.
    let (mut dev, fs) = checked_pair();
    let big = fs.stat(&dev, "big").unwrap();
    let mut dir = [0u8; BLOCK_SIZE];
    dev.read_block(DIR_BLOCK, &mut dir).unwrap();
    dir[2 * SLOT_BYTES + 40..][..8].copy_from_slice(&(big.start as u64).to_le_bytes());
    dir[2 * SLOT_BYTES..][..3].copy_from_slice(b"big");
    dev.write_block(DIR_BLOCK, &dir).unwrap();
    let found = problems(&fs, &dev).1;
    assert!(
        found.contains(&Problem::Duplicate("big".into())),
        "{found:?}"
    );
    assert!(
        found.contains(&Problem::Overlap("big".into(), "big".into())),
        "{found:?}"
    );
}

/// An entry written before checksums (flags exactly "used") reads as it did, is counted, and
/// gains a checksum when next written.
#[test]
fn an_entry_without_a_checksum_is_unchecked_until_written() {
    let (mut dev, mut fs) = checked_pair();
    let mut dir = [0u8; BLOCK_SIZE];
    dev.read_block(DIR_BLOCK, &mut dir).unwrap();
    dir[SLOT_BYTES + 56..][..8].copy_from_slice(&1u64.to_le_bytes());
    dev.write_block(DIR_BLOCK, &dir).unwrap();
    assert_eq!(fs.read(&dev, "big").map(|b| b.len()), Ok(BLOCK_SIZE + 100));
    let (sum, found) = problems(&fs, &dev);
    assert_eq!((sum.unchecked, found.len()), (1, 0));
    fs.replace(&mut dev, "big", b"new").unwrap();
    assert_eq!(problems(&fs, &dev).0.unchecked, 0);
}

/// A damaged extent that reaches a neighbour costs the neighbour nothing on `rm` or overwrite.
#[test]
fn removing_or_overwriting_a_damaged_entry_spares_its_neighbour() {
    let (dev, fs) = checked_pair();
    let two = fs.stat(&dev, "two").unwrap();
    // `big`'s start moved onto `two`'s block; then `big`'s length running into it.
    for (field, value) in [(40, two.start as u64), (48, 3 * BLOCK_SIZE as u64)] {
        for overwrite in [false, true] {
            let (mut dev, mut fs) = checked_pair();
            let mut dir = [0u8; BLOCK_SIZE];
            dev.read_block(DIR_BLOCK, &mut dir).unwrap();
            dir[SLOT_BYTES + field..][..8].copy_from_slice(&value.to_le_bytes());
            if field == 40 {
                // One block, so that only the neighbour's block is in reach.
                dir[SLOT_BYTES + 48..][..8].copy_from_slice(&6u64.to_le_bytes());
            }
            dev.write_block(DIR_BLOCK, &dir).unwrap();
            if overwrite {
                fs.replace(&mut dev, "big", b"fresh").unwrap();
                assert_eq!(fs.read(&dev, "big").as_deref(), Ok(&b"fresh"[..]));
            } else {
                fs.remove(&mut dev, "big").unwrap();
                assert_eq!(fs.stat(&dev, "big"), Err(FsError::NotFound));
            }
            assert_eq!(fs.read(&dev, "two").as_deref(), Ok(&b"second"[..]));
            let (sum, found) = problems(&fs, &dev);
            assert_eq!(sum.unchecked, 0);
            assert!(
                found.iter().all(|p| matches!(p, Problem::Leaked { .. })),
                "field {field}, overwrite {overwrite}: {found:?}"
            );
        }
    }
}

/// Flip the bit of data block `b` in the block map.
fn flip_bit(dev: &mut MemBlockDevice, b: usize) {
    flip(dev, BITMAP_BLOCK, b / 8, 1 << (b % 8));
}

/// The checked pair with `big`'s first block marked free and block 40 leaked, and no commit record
/// left for the next mount to replay over the damage.
fn damaged_map() -> (MemBlockDevice, Filesystem) {
    let (mut dev, fs) = checked_pair();
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    flip_bit(&mut dev, 0);
    flip_bit(&mut dev, 40);
    (dev, fs)
}

fn map(dev: &MemBlockDevice) -> [u8; BLOCK_SIZE] {
    let mut b = [0u8; BLOCK_SIZE];
    dev.read_block(BITMAP_BLOCK, &mut b).unwrap();
    b
}

#[test]
fn repair_rebuilds_the_block_map_and_writes_nothing_else() {
    let (mut dev, mut fs) = damaged_map();
    let before = dev.snapshot();
    let done = Repair::Done {
        freed: 1,
        claimed: 1,
    };
    let mut counted = FaultDevice::new(&mut dev, usize::MAX);
    assert_eq!(fs.repair(&mut counted, |_| {}), Ok(done));
    // Two journalled blocks, the erase and the map: 2 journal writes, flush, record, flush,
    // 2 home writes, flush.
    assert_eq!(counted.used(), 8);
    assert_eq!(problems(&fs, &dev).0.problems, 0);
    // Past the journal, only the block map differs (the returned block held zeros already).
    let after = dev.snapshot();
    for i in DIR_BLOCK..dev.num_blocks() {
        if i != BITMAP_BLOCK {
            let mut now = [0u8; BLOCK_SIZE];
            dev.read_block(i, &mut now).unwrap();
            dev.restore(&before);
            let mut was = [0u8; BLOCK_SIZE];
            dev.read_block(i, &mut was).unwrap();
            dev.restore(&after);
            assert_eq!(now, was, "block {i}");
        }
    }
    let nothing = Repair::Done {
        freed: 0,
        claimed: 0,
    };
    let mut counting = FaultDevice::new(&mut dev, usize::MAX);
    assert_eq!(fs.repair(&mut counting, |_| {}), Ok(nothing));
    assert_eq!(counting.used(), 0);
}

#[test]
fn a_repair_is_all_or_nothing_at_every_crash_point() {
    let (mut base, _) = damaged_map();
    let snap = base.snapshot();
    let damaged = map(&base);
    let (mut healthy, _) = checked_pair();
    let good = map(&healthy);
    healthy.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    let mut seen = [false; 2];
    // 2 journal writes, flush, record, flush, 2 home writes, flush, and one past the end.
    for allow in 0..=9 {
        base.restore(&snap);
        let mut fs = Filesystem::mount(&mut base).unwrap();
        let _ = fs.repair(&mut FaultDevice::new(&mut base, allow), |_| {});
        let fs = Filesystem::mount(&mut base).unwrap();
        let now = map(&base);
        assert!(now == good || now == damaged, "torn map (allow={allow})");
        seen[usize::from(now == good)] = true;
        assert_eq!(fs.read(&base, "big"), Ok(vec![7u8; BLOCK_SIZE + 100]));
        assert_eq!(fs.read(&base, "two").as_deref(), Ok(&b"second"[..]));
    }
    assert_eq!(seen, [true, true]);
}

#[test]
fn repair_refuses_when_the_owned_blocks_are_not_known() {
    // Each leaves a leak behind that a careless rebuild would hand back: data rot, a shortened
    // length, a lost "used" flag, a start off the device, and one object moved onto another.
    let (probe, fs) = checked_pair();
    let big = fs.stat(&probe, "big").unwrap();
    let two = fs.stat(&probe, "two").unwrap();
    for (block, byte, mask) in [
        (big.start, 0, 0x01),
        (DIR_BLOCK, SLOT_BYTES + 49, 0x10),
        (DIR_BLOCK, SLOT_BYTES + 56, 0x01),
        (DIR_BLOCK, SLOT_BYTES + 47, 0xFF),
        (DIR_BLOCK, SLOT_BYTES + 40, (big.start ^ two.start) as u8),
    ] {
        let (mut dev, mut fs) = damaged_map();
        flip(&mut dev, block, byte, mask);
        let before = map(&dev);
        let mut counting = FaultDevice::new(&mut dev, usize::MAX);
        let got = fs.repair(&mut counting, |_| {});
        assert!(
            matches!(got, Ok(Repair::Refused { blockers }) if blockers > 0),
            "block {block} byte {byte}: {got:?}"
        );
        assert_eq!(counting.used(), 0);
        assert_eq!(map(&dev), before);
    }
}

#[test]
fn an_owned_block_marked_free_is_never_allocated() {
    for overwrite in [false, true] {
        let (mut dev, mut fs) = checked_pair();
        for b in 0..3 {
            flip_bit(&mut dev, b);
        }
        if overwrite {
            fs.replace(&mut dev, "two", &[1u8; 2 * BLOCK_SIZE]).unwrap();
        } else {
            fs.create(&mut dev, "new", &[1u8; 2 * BLOCK_SIZE]).unwrap();
        }
        assert_eq!(fs.read(&dev, "big"), Ok(vec![7u8; BLOCK_SIZE + 100]));
        assert_eq!(problems(&fs, &dev).0.problems, 0, "overwrite {overwrite}");
    }
}

/// Put `value` into an entry field of `slot`, with no commit record left to replay over it.
fn damage_slot(dev: &mut MemBlockDevice, slot: usize, field: usize, value: &[u8]) {
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    let mut dir = [0u8; BLOCK_SIZE];
    dev.read_block(DIR_BLOCK, &mut dir).unwrap();
    dir[slot * SLOT_BYTES + field..][..value.len()].copy_from_slice(value);
    dev.write_block(DIR_BLOCK, &dir).unwrap();
}

/// Refused slots write nothing.
fn refused(fs: &mut Filesystem, dev: &mut MemBlockDevice, slot: usize) {
    let mut counting = FaultDevice::new(dev, usize::MAX);
    assert_eq!(fs.drop_damaged(&mut counting, slot), Ok(Dropped::Refused));
    assert_eq!(counting.used(), 0, "slot {slot}");
}

/// Every way `fsck` blames a slot: that slot alone is taken, only the directory changes, and then
/// `fsck` finds nothing but leaks and `repair` returns them (ADR-304).
#[test]
fn a_damaged_entry_is_dropped_and_then_the_map_repairs() {
    let (d, f) = checked_pair();
    let two = f.stat(&d, "two").unwrap();
    let far = u64::MAX.to_le_bytes();
    let onto_two = (two.start as u64).to_le_bytes();
    // (entry field of `big` in slot 1, bytes): start off the device, start on the neighbour,
    // length into the neighbour, a bad name, the neighbour's name, a lost "used" flag, rot.
    let cases: [(usize, &[u8]); 7] = [
        (40, &far),
        (40, &onto_two),
        (48, &(3 * BLOCK_SIZE as u64).to_le_bytes()),
        (0, b"/"),
        (0, b"two"),
        (56, &[0]),
        (60, &[0xAA]),
    ];
    for (field, value) in cases {
        let (mut dev, mut fs) = checked_pair();
        damage_slot(&mut dev, 1, field, value);
        assert_eq!(problems(&fs, &dev).0.damaged, slots(&[1]), "field {field}");
        for healthy in [0, 2, 3, MAX_FILES, MAX_FILES + 1] {
            refused(&mut fs, &mut dev, healthy);
        }
        let map_before = map(&dev);
        let mut counting = FaultDevice::new(&mut dev, usize::MAX);
        assert!(matches!(
            fs.drop_damaged(&mut counting, 1),
            Ok(Dropped::Done { .. })
        ));
        // One journalled block.
        assert_eq!(counting.used(), 6);
        assert_eq!(map(&dev), map_before);
        assert_eq!(fs.read(&dev, "two").as_deref(), Ok(&b"second"[..]));
        let found = problems(&fs, &dev).1;
        assert!(
            found.iter().all(|p| matches!(p, Problem::Leaked { .. })),
            "field {field}: {found:?}"
        );
        assert!(matches!(
            fs.repair(&mut dev, |_| {}),
            Ok(Repair::Done { .. })
        ));
        assert_eq!(problems(&fs, &dev).0.problems, 0);
        assert_eq!(fs.read(&dev, "two").as_deref(), Ok(&b"second"[..]));
    }
}

/// Entries trusted alike that conflict are both offered; a fault at any point of the drop leaves
/// the directory wholly old or wholly new.
#[test]
fn an_undecidable_conflict_offers_both_and_the_drop_is_one_transaction() {
    let (mut dev, fs) = checked_pair();
    for slot in [1, 2] {
        damage_slot(&mut dev, slot, 56, &1u64.to_le_bytes());
    }
    damage_slot(&mut dev, 2, 0, b"big");
    assert_eq!(problems(&fs, &dev).0.damaged, slots(&[1, 2]));

    let dir_of = |dev: &MemBlockDevice| {
        let mut b = [0u8; BLOCK_SIZE];
        dev.read_block(DIR_BLOCK, &mut b).unwrap();
        b
    };
    let (mut dev, _) = checked_pair();
    damage_slot(&mut dev, 1, 40, &u64::MAX.to_le_bytes());
    let (start, old) = (dev.snapshot(), dir_of(&dev));
    let mut new = old;
    new[SLOT_BYTES..2 * SLOT_BYTES].fill(0);
    for allow in 0..=6 {
        dev.restore(&start);
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let _ = fs.drop_damaged(&mut FaultDevice::new(&mut dev, allow), 1);
        Filesystem::mount(&mut dev).unwrap();
        let now = dir_of(&dev);
        assert!(now == old || now == new, "allow {allow}");
    }
}

/// The blame falls on the less trusted entry even when it holds the higher slot, and a slot that
/// is not live still tells its name, so a machine record's remains are kept.
#[test]
fn the_later_of_two_conflicting_entries_is_blamed_when_it_is_the_damaged_one() {
    let (mut dev, mut fs) = checked_pair();
    damage_slot(&mut dev, 2, 0, b"big");
    assert_eq!(problems(&fs, &dev).0.damaged, slots(&[2]));
    refused(&mut fs, &mut dev, 1);

    damage_slot(&mut dev, 2, 0, b".users\0");
    damage_slot(&mut dev, 2, 56, &[0]);
    assert_eq!(
        fs.slot_name(&dev, 2)
            .unwrap()
            .map(|n| n.as_str() == ".users"),
        Some(true)
    );
}

/// A map with `leaks` blocks marked used and owned by nobody, each still holding bytes, spread
/// so that they need more than one transaction; `big`'s first block is also marked free.
fn leaked_with_bytes(leaks: usize) -> MemBlockDevice {
    let mut dev = fresh(200);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "big", &body(7, BLOCK_SIZE + 100))
        .unwrap();
    fs.create(&mut dev, "two", b"second").unwrap();
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    flip_bit(&mut dev, 0);
    for b in 10..10 + leaks {
        flip_bit(&mut dev, b);
        dev.write_block(FILE_DATA_START + b, &[0xA5; BLOCK_SIZE])
            .unwrap();
    }
    // A bit past the end of the device names no block: it is cleared and nothing is written there.
    flip_bit(&mut dev, 300);
    dev
}

/// ADR-308: at every crash point, a block that no object owns and the map calls free is all
/// zeros, and a live object's blocks are untouched.
#[test]
fn a_returned_block_is_erased_at_every_crash_point() {
    let leaks = ERASE_PER_COMMIT + 5;
    let mut dev = leaked_with_bytes(leaks);
    let snap = dev.snapshot();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    let mut counting = FaultDevice::new(&mut dev, usize::MAX);
    let done = Repair::Done {
        freed: leaks + 1,
        claimed: 1,
    };
    assert_eq!(fs.repair(&mut counting, |_| {}), Ok(done));
    let total = counting.used();
    for allow in 0..=total + 1 {
        dev.restore(&snap);
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let _ = fs.repair(&mut FaultDevice::new(&mut dev, allow), |_| {});
        let fs = Filesystem::mount(&mut dev).unwrap();
        let now = map(&dev);
        let owned: Vec<usize> = fs
            .list(&dev)
            .unwrap()
            .iter()
            .flat_map(|e| (e.start..e.start + e.blocks()).map(|b| b - FILE_DATA_START))
            .collect();
        for b in (0..200).filter(|b| !owned.contains(b)) {
            if now[b / 8] & (1 << (b % 8)) == 0 {
                let mut blk = [0u8; BLOCK_SIZE];
                dev.read_block(FILE_DATA_START + b, &mut blk).unwrap();
                assert!(
                    blk == [0u8; BLOCK_SIZE],
                    "free and not erased: {b}, allow={allow}"
                );
            }
        }
        assert_eq!(
            fs.read(&dev, "big"),
            Ok(body(7, BLOCK_SIZE + 100)),
            "allow={allow}"
        );
        assert_eq!(fs.read(&dev, "two").as_deref(), Ok(&b"second"[..]));
    }
    assert_eq!(
        problems(&Filesystem::mount(&mut dev).unwrap(), &dev)
            .0
            .problems,
        0
    );
}

/// An exact multiple of a transaction's erases needs no further, empty commit.
#[test]
fn a_full_transaction_of_erases_is_the_last() {
    let mut dev = fresh(200);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    for b in 0..ERASE_PER_COMMIT {
        flip_bit(&mut dev, b);
    }
    let mut counting = FaultDevice::new(&mut dev, usize::MAX);
    assert!(matches!(
        fs.repair(&mut counting, |_| {}),
        Ok(Repair::Done { .. })
    ));
    // One transaction of the bound: n journal writes, flush, record, flush, n home, flush.
    assert_eq!(counting.used(), 2 * (ERASE_PER_COMMIT + 1) + 4);
}

// ---- ADR-312: the machine records and the header have a second copy ------------------------

const USERS: &str = ".users";
const OLD: &[u8] = b"ada:old-password";
const NEW: &[u8] = b"ada:new-password";

fn dir_block(dev: &MemBlockDevice) -> [u8; BLOCK_SIZE] {
    let mut b = [0u8; BLOCK_SIZE];
    dev.read_block(DIR_BLOCK, &mut b).unwrap();
    b
}

/// The slot whose name field is `name`.
fn slot_of(dev: &MemBlockDevice, name: &str) -> usize {
    let dir = dir_block(dev);
    let mut field = [0u8; MAX_NAME];
    field[..name.len()].copy_from_slice(name.as_bytes());
    (1..64)
        .find(|s| dir[s * SLOT_BYTES..][..MAX_NAME] == field)
        .unwrap_or_else(|| panic!("no slot named {name}"))
}

fn start_of(dev: &MemBlockDevice, slot: usize) -> usize {
    u64::from_le_bytes(
        dir_block(dev)[slot * SLOT_BYTES + 40..][..8]
            .try_into()
            .unwrap(),
    ) as usize
}

/// Damage behind the filesystem's back, with no commit record left to replay over it.
fn rot(dev: &mut MemBlockDevice, block: usize, byte: usize, mask: u8) {
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    flip(dev, block, byte, mask);
}

fn rot_data(dev: &mut MemBlockDevice, name: &str) {
    let block = start_of(dev, slot_of(dev, name));
    rot(dev, block, 0, 0x40);
}

fn wipe_slot(dev: &mut MemBlockDevice, name: &str) {
    let slot = slot_of(dev, name);
    damage_slot(dev, slot, 0, &[0u8; SLOT_BYTES]);
}

/// A machine whose account record holds `NEW`.
fn with_accounts() -> (MemBlockDevice, Filesystem) {
    let mut dev = fresh(64);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, "notes", b"plain object").unwrap();
    fs.create(&mut dev, USERS, OLD).unwrap();
    fs.replace(&mut dev, USERS, NEW).unwrap();
    (dev, fs)
}

fn users(dev: &mut MemBlockDevice) -> Result<Vec<u8>, FsError> {
    Filesystem::mount(dev)?.read(dev, USERS)
}

#[test]
fn a_record_copy_has_a_name_no_caller_can_give_and_is_not_listed() {
    let (mut dev, mut fs) = with_accounts();
    for copy in ["/users", "/owners"] {
        assert_eq!(fs.create(&mut dev, copy, OLD), Err(FsError::BadName));
        assert_eq!(fs.replace(&mut dev, copy, OLD), Err(FsError::BadName));
        assert_eq!(fs.remove(&mut dev, copy), Err(FsError::BadName));
        assert_eq!(fs.read(&dev, copy), Err(FsError::BadName));
        assert_eq!(fs.stat(&dev, copy), Err(FsError::BadName));
    }
    let names: Vec<_> = fs.list(&dev).unwrap().into_iter().map(|e| e.name).collect();
    assert_eq!(names, ["notes", USERS]);
    let mut seen = 0;
    fs.for_each(&dev, |_, _, _| seen += 1).unwrap();
    assert_eq!(seen, 2);
    let (sum, found) = problems(&fs, &dev);
    assert_eq!((sum.objects, found), (2, Vec::new()));
    // A healthy namespace is not written by a mount (no commit left to replay).
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    let mut counting = FaultDevice::new(&mut dev, 0);
    Filesystem::mount(&mut counting).unwrap();
}

/// Each damage to one side of the record: a mount restores the newest bytes, and again does nothing.
#[test]
fn a_damaged_record_is_restored_from_its_copy() {
    type Damage = fn(&mut MemBlockDevice);
    let cases: [(&str, Damage); 8] = [
        ("data", |d| rot_data(d, USERS)),
        ("slot wiped", |d| wipe_slot(d, USERS)),
        ("used flag", |d| damage_slot(d, slot_of(d, USERS), 56, &[0])),
        ("name", |d| damage_slot(d, slot_of(d, USERS), 0, b"/x")),
        ("start", |d| {
            damage_slot(d, slot_of(d, USERS), 40, &u64::MAX.to_le_bytes())
        }),
        ("length", |d| damage_slot(d, slot_of(d, USERS), 48, &[3])),
        ("checksum", |d| {
            damage_slot(d, slot_of(d, USERS), 60, &[0xAA])
        }),
        ("copy data", |d| rot_data(d, "/users")),
    ];
    for (what, damage) in cases {
        let (mut dev, _) = with_accounts();
        damage(&mut dev);
        assert_eq!(users(&mut dev), Ok(NEW.to_vec()), "{what}");
        // Both sides are whole again, and nothing else was touched.
        rot_data(&mut dev, USERS);
        assert_eq!(users(&mut dev), Ok(NEW.to_vec()), "{what}, twice");
        let fs = Filesystem::mount(&mut dev).unwrap();
        assert_eq!(fs.read(&dev, "notes").as_deref(), Ok(&b"plain object"[..]));
    }
}

#[test]
fn with_both_copies_bad_the_record_is_damaged_and_never_absent() {
    type Damage = fn(&mut MemBlockDevice);
    let cases: [(&str, Damage); 5] = [
        ("both data", |d| {
            rot_data(d, USERS);
            rot_data(d, "/users");
        }),
        ("both slots wiped", |d| {
            wipe_slot(d, USERS);
            wipe_slot(d, "/users");
        }),
        ("slot wiped, copy data", |d| {
            rot_data(d, "/users");
            wipe_slot(d, USERS);
        }),
        ("data, copy slot wiped", |d| {
            rot_data(d, USERS);
            wipe_slot(d, "/users");
        }),
        ("the whole directory block", |d| {
            d.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
            d.write_block(DIR_BLOCK, &[0u8; BLOCK_SIZE]).unwrap();
        }),
    ];
    for (what, damage) in cases {
        let (mut dev, _) = with_accounts();
        damage(&mut dev);
        for _ in 0..2 {
            assert_eq!(
                users(&mut dev),
                Err(FsError::Damaged(USERS.into())),
                "{what}"
            );
        }
        let fs = Filesystem::mount(&mut dev).unwrap();
        let mut out = [0u8; 64];
        assert_eq!(
            fs.read_into(&dev, USERS, &mut out),
            Err(FsError::Damaged(USERS.into())),
            "{what}"
        );
    }
    // A machine that never had accounts has none.
    assert_eq!(users(&mut fresh(8)), Err(FsError::NotFound));
    // Removing a record removes both copies: nothing brings it back.
    let (mut dev, mut fs) = with_accounts();
    fs.remove(&mut dev, USERS).unwrap();
    assert_eq!(users(&mut dev), Err(FsError::NotFound));
}

/// What a kernel without this leaves after a password change: the record new, the copy old.
fn stale_copy() -> MemBlockDevice {
    let mut dev = fresh(64);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.create(&mut dev, USERS, OLD).unwrap();
    let slot = slot_of(&dev, "/users");
    let entry = dir_block(&dev)[slot * SLOT_BYTES..][..SLOT_BYTES].to_vec();
    let start = start_of(&dev, slot);
    let mut data = [0u8; BLOCK_SIZE];
    dev.read_block(start, &mut data).unwrap();
    fs.replace(&mut dev, USERS, NEW).unwrap();
    assert_eq!(
        (slot_of(&dev, "/users"), start_of(&dev, slot)),
        (slot, start)
    );
    damage_slot(&mut dev, slot, 0, &entry);
    dev.write_block(start, &data).unwrap();
    dev
}

#[test]
fn an_older_copy_never_replaces_a_newer_record() {
    // The record is intact: it wins, and the copy is brought up to date.
    let mut dev = stale_copy();
    assert_eq!(users(&mut dev), Ok(NEW.to_vec()));
    wipe_slot(&mut dev, USERS);
    assert_eq!(users(&mut dev), Ok(NEW.to_vec()));
    // The record rotted before anything healed the copy: the old password does not come back,
    // whether it is the bytes, the length or the start that went.
    for (field, mask) in [(None, 0x40), (Some(48), 0x01), (Some(40), 0x20)] {
        let mut dev = stale_copy();
        match field {
            None => rot_data(&mut dev, USERS),
            Some(f) => {
                let at = slot_of(&dev, USERS) * SLOT_BYTES + f;
                rot(&mut dev, DIR_BLOCK, at, mask);
            }
        }
        assert_eq!(
            users(&mut dev),
            Err(FsError::Damaged(USERS.into())),
            "{field:?}"
        );
    }
}

/// The same rule holds for a demotion: a rotted record does not give the old role back.
#[test]
fn a_stale_copy_never_returns_a_role() {
    let (mut dev, mut fs) = with_accounts();
    fs.replace(&mut dev, USERS, b"eve:admin").unwrap();
    let slot = slot_of(&dev, "/users");
    let entry = dir_block(&dev)[slot * SLOT_BYTES..][..SLOT_BYTES].to_vec();
    let start = start_of(&dev, slot);
    let mut data = [0u8; BLOCK_SIZE];
    dev.read_block(start, &mut data).unwrap();
    fs.replace(&mut dev, USERS, b"eve:viewer").unwrap();
    damage_slot(&mut dev, slot, 0, &entry);
    dev.write_block(start, &data).unwrap();
    rot_data(&mut dev, USERS);
    assert_eq!(users(&mut dev), Err(FsError::Damaged(USERS.into())));
}

#[test]
fn an_image_without_copies_mounts_and_gains_them() {
    let (mut dev, _) = with_accounts();
    // As an older kernel left it: no copy slot, no tail.
    wipe_slot(&mut dev, "/users");
    let mut map = map(&dev);
    map[BLOCK_SIZE - 64..].fill(0);
    dev.write_block(BITMAP_BLOCK, &map).unwrap();
    assert_eq!(users(&mut dev), Ok(NEW.to_vec()));
    rot_data(&mut dev, USERS);
    assert_eq!(users(&mut dev), Ok(NEW.to_vec()));
}

#[test]
fn a_record_write_and_a_restore_are_all_or_nothing_at_every_crash_point() {
    let (mut dev, _) = with_accounts();
    let snap = dev.snapshot();
    let total = {
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let mut counting = FaultDevice::new(&mut dev, usize::MAX);
        fs.replace(&mut counting, USERS, OLD).unwrap();
        counting.used()
    };
    for allow in 0..=total + 1 {
        dev.restore(&snap);
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        let _ = fs.replace(&mut FaultDevice::new(&mut dev, allow), USERS, OLD);
        let now = users(&mut dev).unwrap();
        assert!(now == OLD || now == NEW, "allow={allow}");
        // The copy is of the same generation.
        wipe_slot(&mut dev, USERS);
        assert_eq!(users(&mut dev), Ok(now), "copy, allow={allow}");
    }
    // The restore a mount makes, cut at every point, is made by a later mount.
    for damage in [rot_data, wipe_slot] {
        dev.restore(&snap);
        damage(&mut dev, USERS);
        let broken = dev.snapshot();
        for allow in 0..=total + 1 {
            dev.restore(&broken);
            let _ = Filesystem::mount(&mut FaultDevice::new(&mut dev, allow));
            assert_eq!(users(&mut dev), Ok(NEW.to_vec()), "allow={allow}");
        }
    }
}

#[test]
fn a_damaged_header_is_restored_and_a_lost_one_is_never_taken_for_a_blank_disk() {
    let tail_magic = BLOCK_SIZE - 64;
    for (block, byte) in [(DIR_BLOCK, 0), (DIR_BLOCK, 8), (BITMAP_BLOCK, tail_magic)] {
        let (mut dev, _) = with_accounts();
        rot(&mut dev, block, byte, 0xFF);
        let fs = Filesystem::mount(&mut dev).unwrap();
        assert_eq!(problems(&fs, &dev).0.problems, 0);
        // And the other one now carries it.
        let other = if block == DIR_BLOCK {
            (BITMAP_BLOCK, tail_magic)
        } else {
            (DIR_BLOCK, 0)
        };
        rot(&mut dev, other.0, other.1, 0xFF);
        assert_eq!(users(&mut dev), Ok(NEW.to_vec()));
    }
    // Both copies bad: refused, and not as `NotFormatted`, which callers format.
    let (mut dev, _) = with_accounts();
    rot(&mut dev, DIR_BLOCK, 0, 0xFF);
    rot(&mut dev, BITMAP_BLOCK, tail_magic, 0xFF);
    let before = dev.snapshot();
    assert_eq!(Filesystem::mount(&mut dev).err(), Some(FsError::Corrupt));
    assert_eq!(dev.snapshot(), before);
    // Both magics gone, only the entries say what this is.
    let mut dir = dir_block(&dev);
    dir[..SLOT_BYTES].fill(0);
    dev.write_block(DIR_BLOCK, &dir).unwrap();
    assert_eq!(Filesystem::mount(&mut dev).err(), Some(FsError::Corrupt));
    // A blank disk is still a blank disk.
    let mut blank = MemBlockDevice::new(FILE_DATA_START + 8);
    assert_eq!(
        Filesystem::mount(&mut blank).err(),
        Some(FsError::NotFormatted)
    );
}

// ---- ADR-329: the directory grows ----------------------------------------------------------

/// The further directory blocks the header names.
fn pointers(dev: &MemBlockDevice) -> Vec<usize> {
    let dir = dir_block(dev);
    (0..MAX_DIR_BLOCKS - 1)
        .map(|k| u64::from_le_bytes(dir[16 + k * 8..][..8].try_into().unwrap()) as usize)
        .filter(|&d| d != 0)
        .collect()
}

fn slots(of: &[usize]) -> SlotSet {
    let mut set = [0u64; MAX_DIR_BLOCKS];
    for &s in of {
        set[s / 64] |= 1 << (s % 64);
    }
    SlotSet(set)
}

fn version(dev: &MemBlockDevice) -> u64 {
    u64::from_le_bytes(dir_block(dev)[8..16].try_into().unwrap())
}

fn block_of(dev: &MemBlockDevice, at: usize) -> [u8; BLOCK_SIZE] {
    let mut b = [0u8; BLOCK_SIZE];
    dev.read_block(at, &mut b).unwrap();
    b
}

/// The directory block number and slot number of `name`.
fn find(dev: &MemBlockDevice, name: &str) -> Option<(usize, usize)> {
    let mut field = [0u8; MAX_NAME];
    field[..name.len()].copy_from_slice(name.as_bytes());
    let mut blocks = vec![DIR_BLOCK];
    blocks.extend(pointers(dev));
    blocks.iter().enumerate().find_map(|(k, &at)| {
        let b = block_of(dev, at);
        (1..64)
            .find(|i| b[i * SLOT_BYTES..][..MAX_NAME] == field)
            .map(|i| (k, k * 64 + i))
    })
}

/// `n` one-block objects `f0..`, after the account and ownership records when `records`.
fn filled(n: usize, records: bool) -> (MemBlockDevice, Filesystem) {
    let mut dev = fresh(300);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    if records {
        fs.create(&mut dev, USERS, NEW).unwrap();
        fs.create(&mut dev, ".owners", b"f0:ada\n").unwrap();
    }
    for i in 0..n {
        fs.create(&mut dev, &alloc::format!("f{i}"), &body(i as u8, 9))
            .unwrap();
    }
    (dev, fs)
}

fn all_read(dev: &mut MemBlockDevice, n: usize) {
    let fs = Filesystem::mount(dev).unwrap();
    for i in 0..n {
        assert_eq!(
            fs.read(dev, &alloc::format!("f{i}")),
            Ok(body(i as u8, 9)),
            "f{i}"
        );
    }
}

#[test]
fn the_sixty_fourth_object_grows_the_directory() {
    let (mut dev, mut fs) = filled(63, false);
    assert_eq!((version(&dev), pointers(&dev).len()), (1, 0));
    let before = block_of(&dev, DIR_BLOCK);
    fs.create(&mut dev, "f63", &body(63, 9)).unwrap();
    assert_eq!((version(&dev), pointers(&dev).len()), (2, 1));
    // The first block's entries are where they were.
    assert_eq!(block_of(&dev, DIR_BLOCK)[64..], before[64..]);
    assert_eq!(find(&dev, "f63"), Some((1, 65)));
    all_read(&mut dev, 64);
    assert_eq!(assert_structurally_sound(&mut dev).len(), 64);
    assert_eq!(problems(&fs, &dev).0.problems, 0);
    // Every verb reaches an entry past the first block.
    fs.replace(&mut dev, "f63", b"new").unwrap();
    assert_eq!(fs.read(&dev, "f63").as_deref(), Ok(&b"new"[..]));
    assert_eq!(fs.create(&mut dev, "f63", b"x"), Err(FsError::Exists));
    assert_eq!(fs.stat(&dev, "f63").map(|e| e.len), Ok(3));
    fs.remove(&mut dev, "f63").unwrap();
    assert_eq!(fs.read(&dev, "f63"), Err(FsError::NotFound));
    // It never shrinks.
    assert_eq!((version(&dev), problems(&fs, &dev).0.problems), (2, 0));
}

#[test]
fn an_image_that_never_grew_is_left_as_it_is() {
    for records in [false, true] {
        let (mut dev, _) = filled(5, records);
        dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
        let before = dev.snapshot();
        Filesystem::mount(&mut dev).unwrap();
        assert_eq!(dev.snapshot(), before);
        assert_eq!(version(&dev), 1);
    }
    // A full first block without copies, as before ADR-312: a mount adds none and grows nothing.
    let (mut dev, mut fs) = filled(61, false);
    fs.create(&mut dev, USERS, NEW).unwrap();
    wipe_slot(&mut dev, "/users");
    // Through the handle already mounted: a mount would give the copy its slot back first.
    fs.create(&mut dev, "last", b"x").unwrap();
    Filesystem::mount(&mut dev).unwrap();
    assert_eq!((version(&dev), find(&dev, "/users")), (1, None));
}

/// Cut at every write and flush: the objects before are whole, and the new one is there or not.
#[test]
fn growing_and_creating_is_old_or_new_at_every_crash_point() {
    // The first block exactly full, with the records and their copies and without.
    let (mut dev, _) = filled(59, true);
    assert_eq!(pointers(&dev).len(), 0);
    let (mut dev2, _) = filled(63, false);
    for (dev, n) in [(&mut dev, 59), (&mut dev2, 63)] {
        let snap = dev.snapshot();
        let new = alloc::format!("f{n}");
        for allow in 0.. {
            dev.restore(&snap);
            let mut fs = Filesystem::mount(dev).unwrap();
            let done = fs
                .create(&mut FaultDevice::new(dev, allow), &new, &body(n as u8, 9))
                .is_ok();
            all_read(dev, n);
            let fs = Filesystem::mount(dev).unwrap();
            match fs.read(dev, &new) {
                Ok(b) => assert_eq!(b, body(n as u8, 9)),
                e => assert_eq!(e, Err(FsError::NotFound), "allow={allow}"),
            }
            assert_eq!(problems(&fs, dev).0.problems, 0, "allow={allow}");
            if done {
                break;
            }
        }
    }
}

#[test]
fn a_record_and_its_copy_are_in_different_directory_blocks() {
    let (dev, _) = filled(0, true);
    assert_eq!(
        find(&dev, USERS).unwrap().0,
        find(&dev, "/users").unwrap().0
    );
    // Growth moves the copies out; a record written after it starts apart.
    let (mut dev, _) = filled(60, true);
    for (name, copy) in [(USERS, "/users"), (".owners", "/owners")] {
        assert_eq!(find(&dev, name).unwrap().0, 0);
        assert_eq!(find(&dev, copy).unwrap().0, 1, "{copy}");
    }
    let (mut late, mut fs) = filled(64, false);
    fs.remove(&mut late, "f0").unwrap();
    fs.create(&mut late, USERS, NEW).unwrap();
    assert_ne!(
        find(&late, USERS).unwrap().0,
        find(&late, "/users").unwrap().0
    );
    // Either directory block lost whole, the record survives. A rewrite keeps them apart.
    let snap = dev.snapshot();
    for at in [DIR_BLOCK, pointers(&dev)[0]] {
        dev.restore(&snap);
        dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
        dev.write_block(at, &[0u8; BLOCK_SIZE]).unwrap();
        assert_eq!(users(&mut dev), Ok(NEW.to_vec()), "block {at} lost");
        let mut fs = Filesystem::mount(&mut dev).unwrap();
        fs.replace(&mut dev, USERS, OLD).unwrap();
        assert_ne!(
            find(&dev, USERS).unwrap().0,
            find(&dev, "/users").unwrap().0
        );
    }
}

#[test]
fn a_lost_or_wrong_directory_pointer_frees_nothing() {
    let (mut dev, _) = filled(70, false);
    let snap = dev.snapshot();
    let at = pointers(&dev)[0];
    let tail = BLOCK_SIZE - 64;
    // Either copy of the pointers damaged: the other restores it.
    for (block, byte) in [(DIR_BLOCK, 16), (DIR_BLOCK, 8), (BITMAP_BLOCK, tail + 24)] {
        dev.restore(&snap);
        rot(&mut dev, block, byte, 0x03);
        all_read(&mut dev, 70);
        let fs = Filesystem::mount(&mut dev).unwrap();
        assert_eq!(problems(&fs, &dev).0.problems, 0, "{block} {byte}");
    }
    // Both damaged: refused without a write, and not as a blank disk.
    dev.restore(&snap);
    rot(&mut dev, DIR_BLOCK, 16, 0x03);
    rot(&mut dev, BITMAP_BLOCK, tail + 24, 0x03);
    let before = dev.snapshot();
    assert_eq!(Filesystem::mount(&mut dev).err(), Some(FsError::Corrupt));
    assert_eq!(dev.snapshot(), before);
    // Damaged under a running system: repair still refuses, and writes nothing.
    dev.restore(&snap);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    rot(&mut dev, DIR_BLOCK, 16, 0x03);
    let mut counting = FaultDevice::new(&mut dev, usize::MAX);
    assert!(matches!(
        fs.repair(&mut counting, |_| {}),
        Ok(Repair::Refused { .. })
    ));
    assert_eq!(counting.used(), 0);
    // A further block that no longer says it is one: its entries are not read, nothing is freed.
    dev.restore(&snap);
    rot(&mut dev, at, 0, 0x01);
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    assert!(problems(&fs, &dev)
        .1
        .contains(&Problem::Directory { block: at }));
    assert!(matches!(
        fs.repair(&mut dev, |_| {}),
        Ok(Repair::Refused { .. })
    ));
    // Zeroed whole, its entries are gone: a mount names it again and repair returns the blocks.
    dev.restore(&snap);
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    dev.write_block(at, &[0u8; BLOCK_SIZE]).unwrap();
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    assert!(matches!(
        fs.repair(&mut dev, |_| {}),
        Ok(Repair::Done { freed: 7, .. })
    ));
    assert_eq!(problems(&fs, &dev).0.problems, 0);
}

#[test]
fn fsck_compares_and_drops_across_directory_blocks() {
    let (mut dev, mut fs) = filled(70, false);
    let at = pointers(&dev)[0];
    let (_, slot) = find(&dev, "f65").unwrap();
    // The name of an entry in the first block, in the second.
    dev.write_block(0, &[0u8; BLOCK_SIZE]).unwrap();
    let mut b = block_of(&dev, at);
    b[slot % 64 * SLOT_BYTES..][..3].copy_from_slice(b"f1\0");
    dev.write_block(at, &b).unwrap();
    let (sum, found) = problems(&fs, &dev);
    assert!(
        found.contains(&Problem::Duplicate("f1".into())),
        "{found:?}"
    );
    assert_eq!(sum.damaged, slots(&[slot]));
    assert!(slot > 64 && slot <= LAST_SLOT);
    assert!(matches!(
        fs.drop_damaged(&mut dev, slot),
        Ok(Dropped::Done { .. })
    ));
    assert!(matches!(
        fs.repair(&mut dev, |_| {}),
        Ok(Repair::Done { .. })
    ));
    assert_eq!(problems(&fs, &dev).0.problems, 0);
    all_read(&mut dev, 65);
}

/// A kernel without ADR-329 refuses a grown image while recovering, before it can write or format:
/// the record's first home index is off every device.
#[test]
fn a_grown_image_marks_its_commit_record() {
    let mark = |dev: &MemBlockDevice| block_of(dev, 0)[24 + 7] & 0x80 != 0;
    let (mut dev, mut fs) = filled(62, false);
    assert!(!mark(&dev));
    fs.create(&mut dev, "f62", b"x").unwrap();
    assert!(!mark(&dev));
    fs.create(&mut dev, "f63", b"x").unwrap();
    assert!(mark(&dev));
    // And after a mount.
    let mut fs = Filesystem::mount(&mut dev).unwrap();
    fs.remove(&mut dev, "f0").unwrap();
    assert!(mark(&dev));
}

/// Device reads and writes a lookup and a create cost, by directory size.
#[test]
fn lookup_and_create_stay_bounded() {
    struct Counting<'a>(&'a mut MemBlockDevice, std::cell::Cell<usize>, usize);
    impl BlockDevice for Counting<'_> {
        fn num_blocks(&self) -> usize {
            self.0.num_blocks()
        }
        fn read_block(&self, i: usize, b: &mut [u8]) -> Result<(), StorageError> {
            self.1.set(self.1.get() + 1);
            self.0.read_block(i, b)
        }
        fn write_block(&mut self, i: usize, b: &[u8]) -> Result<(), StorageError> {
            self.2 += 1;
            self.0.write_block(i, b)
        }
        fn flush(&mut self) -> Result<(), StorageError> {
            Ok(())
        }
    }
    for n in [62, 63, 126, MAX_FILES - 1] {
        let (mut dev, mut fs) = filled(n, false);
        let mut c = Counting(&mut dev, Default::default(), 0);
        fs.stat(&c, &alloc::format!("f{}", n - 1)).unwrap();
        let stat = c.1.replace(0);
        assert!(fs.stat(&c, "absent").is_err());
        let miss = c.1.replace(0);
        fs.create(&mut c, "one", b"x").unwrap();
        println!(
            "{n} objects: stat {stat} reads, miss {miss}, create {} reads {} writes",
            c.1.get(),
            c.2
        );
        assert!(stat <= 1 + MAX_DIR_BLOCKS && miss <= 1 + MAX_DIR_BLOCKS);
    }
}

#[test]
fn a_directory_block_the_map_calls_free_is_never_allocated() {
    let (mut dev, mut fs) = filled(70, false);
    let at = pointers(&dev)[0];
    let b = at - FILE_DATA_START;
    flip(&mut dev, BITMAP_BLOCK, b / 8, 1 << (b % 8));
    // Fill every block the map calls free.
    let mut i = 0;
    while fs
        .create(&mut dev, &alloc::format!("g{i}"), &body(1, 2 * BLOCK_SIZE))
        .is_ok()
    {
        i += 1;
    }
    // Nothing took the block: no object, and no second pointer to it.
    let entries = fs.list(&dev).unwrap();
    assert_eq!(entries.len(), 70 + i);
    assert!(entries
        .iter()
        .all(|e| !(e.start..e.start + e.blocks()).contains(&at)));
    assert_eq!(pointers(&dev).iter().filter(|&&p| p == at).count(), 1);
    all_read(&mut dev, 70);
}
