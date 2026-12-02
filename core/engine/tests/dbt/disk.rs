use super::*;
use appine_engine::{DbtCacheImage, dbt_cache_fingerprint, import_dbt_templates, trim_dbt_pool};

const SOURCE: DbtSource = DbtSource {
    start: CODE,
    len: PAGE_SIZE * 2,
    id: [1, 2, 3, 4, 5],
};
const START: u64 = CODE + 0x640;
const LOOP: u64 = CODE + PAGE_SIZE - 16;

fn guest() -> Guest {
    let mut g = Guest::with_data();
    let sub = START + 128;
    g.code(
        START,
        &[
            bl(START, sub),
            cbnz_x0(START + 4, START + 12),
            SVC,
            0xf1000c1f, // cmp x0, #3
            b_cond(START + 16, START + 24, 0),
            SVC,
            0x37000040, // tbnz w0, #0, +8
            SVC,
            ADD_X1_1,
            SVC,
        ],
    );
    g.code(sub, &[movz_x0(3), 0xf9000080, 0xf9000480, RET]); // str x0,[x4,#0/8]
    g.code(
        LOOP,
        &[
            0xad405854,
            0xad405c95,
            0xad416858,
            0x91010042,
            0xad416c99,
            0x91010084,
            0x4ef587bd,
            0x4ef487bd,
            0x4ef887bd,
            0x4ef987bd,
            0xeb0200df,
            b_cond(LOOP + 44, LOOP, 1),
            SVC,
        ],
    );
    g
}

fn execute(dbt: &mut Dbt, g: &mut Guest) -> [u64; 2] {
    g.cpu.state_mut().x[4] = DATA;
    assert_eq!(g.run_at(dbt, START), 3);
    assert_eq!(g.cpu.state().x[1], 1);
    assert_eq!((g.data(0, 0), g.data(0, 8)), (3, 3));
    g.cpu.state_mut().x[2] = DATA + 64;
    g.cpu.state_mut().x[4] = DATA + 64;
    g.cpu.state_mut().x[6] = DATA + 64 * 33;
    g.run_at(dbt, LOOP);
    assert_eq!(g.cpu.state().x[2], DATA + 64 * 33);
    g.cpu.state().v[29]
}

#[test]
fn disk_templates_round_trip_and_grow() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    assert_ne!(
        dbt_cache_fingerprint(DbtRegs::Default),
        dbt_cache_fingerprint(DbtRegs::Go)
    );
    for regs in [DbtRegs::Default, DbtRegs::Go] {
        trim_dbt_pool();
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let expected = execute(&mut dbt, &mut guest());
        assert!(dbt.stats().fast_loops > 0 && dbt.stats().insns_grouped > 0);
        let count = dbt.space().block_count();
        assert!(
            dbt.space()
                .export_source(&SOURCE, None, count + 1, 0)
                .is_none()
        );
        assert!(
            dbt.space()
                .export_source(&SOURCE, None, 0, usize::MAX)
                .is_none()
        );
        let image = dbt.space().export_source(&SOURCE, None, count, 0).unwrap();
        drop(dbt);
        trim_dbt_pool();

        let mut partial = guest();
        partial.mmu.unmap(CODE + PAGE_SIZE, PAGE_SIZE).unwrap();
        let private = DbtSpace::new(0, regs).unwrap();
        let available = private
            .prewarm_source(&partial.mmu, &SOURCE, &image)
            .unwrap();
        assert!(available > 0 && available < count);
        let registered = DbtSpace::new(0, regs).unwrap();
        registered.set_memops(&[DbtMemop {
            pc: START,
            kind: MEMOP_MEMSET,
            reserved: 0,
        }]);
        assert_eq!(
            registered.prewarm_source(&guest().mmu, &SOURCE, &image),
            Ok(count - 1)
        );
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let mut g = guest();
        assert_eq!(
            dbt.space().prewarm_source(&g.mmu, &SOURCE, &image),
            Ok(count)
        );
        assert_eq!(dbt.space().prewarm_source(&g.mmu, &SOURCE, &image), Ok(0));
        assert_eq!(execute(&mut dbt, &mut g), expected);
        assert_eq!(dbt.stats().blocks, 0);

        let extra = CODE + 0x1800;
        g.code(extra, &[movz_x0(41), SVC]);
        assert_eq!(g.run_at(&mut dbt, extra), 41);
        let grown = dbt
            .space()
            .export_source(&SOURCE, Some(&image), count + 1, 0)
            .unwrap();
        assert!(grown.as_bytes().len() > image.as_bytes().len());
        drop(dbt);
        trim_dbt_pool();
        assert_eq!(import_dbt_templates(&grown, &SOURCE, regs), Ok(count + 1));
        let mut dbt = Dbt::with_regs(regs).unwrap();
        let mut g = guest();
        assert_eq!(execute(&mut dbt, &mut g), expected);
        g.code(extra, &[movz_x0(41), SVC]);
        assert_eq!(g.run_at(&mut dbt, extra), 41);
        assert_eq!(dbt.stats().blocks_shared, dbt.stats().blocks);
        assert!(dbt.stats().blocks > 0);
    }
}

fn word(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn put(bytes: &mut [u8], off: usize, value: u32) {
    bytes[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

// Independent contiguous-input XXH64 reference; the engine hashes two discontiguous slices.
fn sign(bytes: &mut [u8]) {
    use std::num::Wrapping as W;
    const P: [W<u64>; 5] = [
        W(11400714785074694791),
        W(14029467366897019727),
        W(1609587929392839161),
        W(9650029242287828579),
        W(2870177450012600261),
    ];
    let rot = |v: W<u64>, n| W(v.0.rotate_left(n));
    let round = |acc, x| rot(acc + x * P[1], 31) * P[0];
    let lane = |b: &[u8]| W(u64::from_le_bytes(b.try_into().unwrap()));
    let input = [&bytes[..120], &bytes[128..]].concat();
    let mut stripes = input.chunks_exact(32);
    let mut lanes = [P[0] + P[1], P[1], W(0), W(0) - P[0]];
    for stripe in &mut stripes {
        for (acc, b) in lanes.iter_mut().zip(stripe.chunks_exact(8)) {
            *acc = round(*acc, lane(b));
        }
    }
    let mut h = rot(lanes[0], 1) + rot(lanes[1], 7) + rot(lanes[2], 12) + rot(lanes[3], 18);
    for x in lanes {
        h = (h ^ round(W(0), x)) * P[0] + P[3];
    }
    h += W(input.len() as u64);
    let mut tail = stripes.remainder().chunks_exact(8);
    for b in &mut tail {
        h = rot(h ^ round(W(0), lane(b)), 27) * P[0] + P[3];
    }
    let mut rest = tail.remainder();
    if rest.len() >= 4 {
        h = rot(h ^ (W(u64::from(word(rest, 0))) * P[0]), 23) * P[1] + P[2];
        rest = &rest[4..];
    }
    for b in rest {
        h = rot(h ^ (W(u64::from(*b)) * P[4]), 11) * P[0];
    }
    h = (h ^ (h >> 33)) * P[1];
    h = (h ^ (h >> 29)) * P[2];
    bytes[120..128].copy_from_slice(&(h ^ (h >> 32)).0.to_le_bytes());
}

#[test]
fn malformed_images_fail_before_any_publication() {
    let _guard = lock_pool();
    let Some(mut dbt) = Dbt::new() else { return };
    appine_engine::install_fault_guard();
    let mut g = guest();
    execute(&mut dbt, &mut g);
    let image = dbt.space().export_source(&SOURCE, None, 1, 0).unwrap();
    let original = image.as_bytes();
    drop(dbt);
    trim_dbt_pool();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let reject = |bytes: Vec<u8>, src: &DbtSource| {
        // The test mutates a genuine engine image to exercise rejection before execution.
        let bytes = unsafe { DbtCacheImage::from_trusted_storage(bytes) };
        assert_eq!(import_dbt_templates(&bytes, src, DbtRegs::Default), Err(()));
        assert_eq!(space.prewarm_source(&g.mmu, src, &bytes), Err(()));
        assert_eq!(space.block_count(), 0);
    };
    let mut signed = original.to_vec();
    sign(&mut signed);
    assert_eq!(signed, original);
    for offset in [0, 8, 12, 16, 20, 24, 40, 56, 64, 72, 112, 116] {
        let mut bytes = original.to_vec();
        bytes[offset] ^= 1;
        sign(&mut bytes);
        reject(bytes, &SOURCE);
    }
    for offset in [24, 120, 128, original.len() - 1] {
        let mut bytes = original.to_vec();
        bytes[offset] ^= 1;
        reject(bytes, &SOURCE);
    }
    for end in [64, 128, 181, original.len() - 1] {
        reject(original[..end].to_vec(), &SOURCE);
    }
    let mut trailing = original.to_vec();
    trailing.push(0);
    let payload = trailing.len() as u32 - 128;
    put(&mut trailing, 116, payload);
    sign(&mut trailing);
    reject(trailing, &SOURCE);
    for src in [
        DbtSource {
            start: CODE + PAGE_SIZE,
            ..SOURCE
        },
        DbtSource {
            len: PAGE_SIZE,
            ..SOURCE
        },
        DbtSource {
            id: [0; 5],
            ..SOURCE
        },
        DbtSource {
            start: u64::MAX - 4095,
            ..SOURCE
        },
    ] {
        reject(original.to_vec(), &src);
    }
    assert_eq!(import_dbt_templates(&image, &SOURCE, DbtRegs::Go), Err(()));

    let mut pos = 128;
    let mut cases = Vec::new();
    let mut tested_cond = false;
    let mut last = 0;
    while pos < original.len() {
        let ng = word(original, pos + 8);
        let nh = word(original, pos + 12);
        let nr = word(original, pos + 16);
        let nl = word(original, pos + 20);
        let host = pos + 48 + 4 * ng as usize;
        let rel = host + 4 * nh as usize;
        let link = rel + 4 * nr as usize;
        cases.extend([
            (pos, 1),
            (pos, CODE as u32 - 4),
            (pos, (CODE + PAGE_SIZE * 2) as u32),
            (pos + 8, 0),
            (pos + 8, 257),
            (pos + 12, 2),
            (pos + 12, 4097),
            (pos + 24, ng + 1),
            (pos + 40, ng + 1),
            (pos + 44, 2),
            (host, 0),
            (host + 4, 0),
            (host + 4, word(original, host + 4) & 0xff00001f),
        ]);
        if ng > 1 && word(original, pos + 44) == 0 {
            cases.push((pos, (CODE + PAGE_SIZE - 4) as u32));
        }
        if nr > 0 {
            let reloc = word(original, rel);
            cases.extend([
                (rel, nh << 4),
                (rel, (reloc & !15) | 5),
                (rel, (reloc & !15) | 15),
                (host + 4 * (reloc >> 4) as usize, 0),
            ]);
        }
        for j in 0..nl as usize {
            let l = link + 16 * j;
            cases.extend([
                (l, u32::MAX),
                (l + 4, nh),
                (l + 8, 3),
                (host + 4 * (word(original, l) & 0x7fff_ffff) as usize, 0),
            ]);
            let branch = word(original, l + 4);
            if branch != u32::MAX {
                tested_cond = true;
                cases.push((host + 4 * branch as usize, 0));
            }
        }
        last = pos;
        pos = link + 16 * nl as usize;
    }
    assert!(tested_cond);
    for (offset, value) in cases {
        let mut bytes = original.to_vec();
        put(&mut bytes, offset, value);
        sign(&mut bytes);
        reject(bytes, &SOURCE);
    }
    let mut mismatch = original.to_vec();
    mismatch[last + 48] ^= 1;
    sign(&mut mismatch);
    let image = unsafe { DbtCacheImage::from_trusted_storage(mismatch) };
    assert_eq!(space.prewarm_source(&g.mmu, &SOURCE, &image), Err(()));
    assert_eq!(space.block_count(), 0);
    let mut cold = Dbt::attach(&space, 0).unwrap();
    execute(&mut cold, &mut guest());
    assert_eq!(cold.stats().blocks_shared, 0);
}

// A fetch through this executable PTE raises SIGBUS after the backing file is truncated.
fn with_truncated_mapping(name: &str, run: impl FnOnce(&Mmu)) {
    use std::os::fd::AsRawFd;

    let path = std::env::temp_dir().join(format!("appine-{name}-{}", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(SOURCE.len).unwrap();
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            SOURCE.len as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(ptr, libc::MAP_FAILED);
    let mut mmu = Mmu::new();
    unsafe {
        mmu.map(
            CODE,
            NonNull::new(ptr.cast()).unwrap(),
            SOURCE.len,
            prot::EXEC,
        )
        .unwrap();
    }
    file.set_len(0).unwrap();
    run(&mmu);
    drop(mmu);
    unsafe { libc::munmap(ptr, SOURCE.len as usize) };
}

#[test]
fn truncated_guest_mapping_rejects_prewarm_and_releases_space() {
    let _guard = lock_pool();
    let Some(mut dbt) = Dbt::new() else { return };
    appine_engine::install_fault_guard();
    let mut g = guest();
    execute(&mut dbt, &mut g);
    let image = dbt.space().export_source(&SOURCE, None, 1, 0).unwrap();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    with_truncated_mapping("prewarm", |mmu| {
        assert_eq!(space.prewarm_source(mmu, &SOURCE, &image), Err(()));
    });
    assert_eq!(space.block_count(), 0);
    let mut runner = Dbt::attach(&space, 0).unwrap();
    execute(&mut runner, &mut guest());
    assert!(runner.stats().blocks > 0);
}

#[test]
fn prewarm_and_sole_runner_publish_each_pc_once() {
    use std::sync::Barrier;

    const N: usize = 512;
    // Use an isolated code base so unlocked concurrent tests at CODE + 0x100 cannot evict
    // templates from the global TEMPLATES_PER_PC chain before export_source runs.
    const BASE: u64 = 0x50_0000;
    const SRC: DbtSource = DbtSource {
        start: BASE,
        len: PAGE_SIZE,
        ..SOURCE
    };
    fn program() -> Guest {
        let mut g = Guest::new();
        for i in 0..N {
            g.code(CODE + 8 * i as u64, &[movz_x0(i as u16), SVC]);
        }
        let host = NonNull::new(g.pages[0].0.as_mut_ptr()).unwrap();
        unsafe {
            g.mmu
                .map(BASE, host, PAGE_SIZE, prot::READ | prot::EXEC)
                .unwrap();
        }
        g
    }
    let _guard = lock_pool();
    let Some(mut seed) = Dbt::new() else { return };
    appine_engine::install_fault_guard();
    let mut g = program();
    for i in 0..N {
        g.run_at(&mut seed, BASE + 8 * i as u64);
    }
    let image = seed.space().export_source(&SRC, None, N, 0).unwrap();
    for _ in 0..8 {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        g.run_at(&mut runner, BASE);
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let g = program();
                start.wait();
                space.prewarm_source(&g.mmu, &SRC, &image).unwrap()
            });
            start.wait();
            for i in 1..N - 1 {
                assert_eq!(g.run_at(&mut runner, BASE + 8 * i as u64), i as u64);
            }
            let installed = reader.join().unwrap();
            assert!((1..N).contains(&installed));
            assert_eq!(
                g.run_at(&mut runner, BASE + 8 * (N - 1) as u64),
                (N - 1) as u64
            );
        });
        assert_eq!(space.block_count(), N);
        space.retire_outside(&[]);
        assert_eq!(space.block_count(), 0);
    }
}

#[test]
fn prewarmed_blocks_appear_in_perf_map() {
    if !Dbt::is_supported() {
        return;
    }
    if std::env::var_os("APPINE_TEST_PREWARM_PERF").is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("APPINE_TEST_PREWARM_PERF", "1")
                .env("APPINE_PERF_MAP", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    appine_engine::install_fault_guard();
    let mut seed = Dbt::new().unwrap();
    let mut g = guest();
    execute(&mut seed, &mut g);
    let image = seed.space().export_source(&SOURCE, None, 1, 0).unwrap();
    let path = format!("/tmp/perf-{}.map", std::process::id());
    let before = std::fs::read_to_string(&path).unwrap();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let count = space.prewarm_source(&g.mmu, &SOURCE, &image).unwrap();
    let after = std::fs::read_to_string(&path).unwrap();
    let entries = after.strip_prefix(&before).unwrap();
    assert_eq!(entries.lines().count(), count);
    assert!(
        entries
            .lines()
            .any(|line| line.ends_with(&format!(" g_{START:x}")))
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn prewarm_skips_when_fault_guard_not_installed() {
    if !Dbt::is_supported() {
        return;
    }
    if std::env::var_os("APPINE_TEST_PREWARM_NO_GUARD").is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env("APPINE_TEST_PREWARM_NO_GUARD", "1")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    let mut seed = Dbt::new().unwrap();
    let mut g = guest();
    execute(&mut seed, &mut g);
    let image = seed.space().export_source(&SOURCE, None, 1, 0).unwrap();
    // Map a truncated file: without an armed guard, touching it would terminate the process.
    with_truncated_mapping("noguard", |mmu| {
        let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
        assert_eq!(space.prewarm_source(mmu, &SOURCE, &image), Ok(0));
        assert_eq!(space.block_count(), 0);
    });
}

#[test]
fn tagged_space_prewarm_requires_shared_ranges_and_exact_span() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    let mut seed = Dbt::new().unwrap();
    let mut g = guest();
    let expected = execute(&mut seed, &mut g);
    let image = seed.space().export_source(&SOURCE, None, 1, 0).unwrap();
    drop(seed);
    trim_dbt_pool();

    // Tagged space without any published shared table must not accept tag-0 blocks.
    let no_shared = DbtSpace::new(0, DbtRegs::Default).unwrap();
    assert!(no_shared.new_tag().is_some());
    assert_eq!(no_shared.prewarm_source(&g.mmu, &SOURCE, &image), Ok(0));
    assert_eq!(no_shared.block_count(), 0);

    // Sub-page shared range covering only [START, START + 64) excludes `sub` (START + 128)
    // and `LOOP` on the same/next page.
    let partial = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let tag = partial.new_tag().unwrap();
    let sub_range = DbtSource {
        start: START,
        len: 64,
        id: SOURCE.id,
    };
    partial.share(&[sub_range]);
    let installed = partial.prewarm_source(&g.mmu, &SOURCE, &image).unwrap();
    assert!(installed > 0);
    let full = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let full_count = full.prewarm_source(&g.mmu, &SOURCE, &image).unwrap();
    assert!(installed < full_count);
    let mut runner = Dbt::attach(&partial, tag).unwrap();
    assert_eq!(execute(&mut runner, &mut guest()), expected);
    assert!(runner.stats().blocks > 0);
}

#[test]
fn merge_images_unions_without_template_arena() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    appine_engine::install_fault_guard();
    let mut g = Guest::new();
    let pc_a = CODE + 0x1400;
    let pc_b = CODE + 0x1500;
    g.code(pc_a, &[movz_x0(11), SVC]);
    g.code(pc_b, &[movz_x0(22), SVC]);

    trim_dbt_pool();
    let mut dbt_a = Dbt::new().unwrap();
    assert_eq!(g.run_at(&mut dbt_a, pc_a), 11);
    let img_a = dbt_a.space().export_source(&SOURCE, None, 1, 0).unwrap();
    drop(dbt_a);

    trim_dbt_pool();
    let mut dbt_b = Dbt::new().unwrap();
    assert_eq!(g.run_at(&mut dbt_b, pc_b), 22);
    let img_b = dbt_b.space().export_source(&SOURCE, None, 1, 0).unwrap();
    drop(dbt_b);

    // Trim the global template arena completely before merging to prove independence.
    trim_dbt_pool();
    let merged = img_a.merge(&img_b, &SOURCE, DbtRegs::Default).unwrap();
    let space = DbtSpace::new(0, DbtRegs::Default).unwrap();
    assert_eq!(space.prewarm_source(&g.mmu, &SOURCE, &merged), Ok(2));
    let mut runner = Dbt::attach(&space, 0).unwrap();
    assert_eq!(g.run_at(&mut runner, pc_a), 11);
    assert_eq!(g.run_at(&mut runner, pc_b), 22);
    assert_eq!(runner.stats().blocks, 0);
}

#[test]
fn has_source_blocks_tracks_live_and_parked_shared_blocks() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    trim_dbt_pool();
    let page0 = DbtSource {
        start: CODE,
        len: PAGE_SIZE,
        id: [10, 20, 0, 30, PAGE_SIZE],
    };
    let page1 = DbtSource {
        start: CODE + PAGE_SIZE,
        len: PAGE_SIZE,
        id: [10, 21, 0, 30, PAGE_SIZE],
    };
    let disjoint = DbtSource {
        start: CODE + PAGE_SIZE * 4,
        len: PAGE_SIZE,
        id: [10, 22, 0, 30, PAGE_SIZE],
    };
    let invalid_sources = [
        DbtSource { start: 0, ..page0 },
        DbtSource {
            start: CODE + 4,
            ..page0
        },
        DbtSource { len: 0, ..page0 },
    ];
    let pc0 = CODE + 0x100;
    let pc1 = CODE + PAGE_SIZE + 0x100;

    // Private tagged blocks must not count as shared source blocks.
    let tagged = DbtSpace::new(0, DbtRegs::Default).unwrap();
    let tag = tagged.new_tag().unwrap();
    let mut g = Guest::new();
    g.code(pc0, &[movz_x0(5), SVC]);
    let mut runner = Dbt::attach(&tagged, tag).unwrap();
    assert_eq!(g.run_at(&mut runner, pc0), 5);
    assert_eq!(tagged.source_block_count(&page0), 0);
    assert!(!tagged.has_source_blocks(&page0));
    drop(runner);
    drop(tagged);

    // Live shared blocks are reported; invalid and disjoint sources return false.
    let key = 0x51a7_cafe;
    {
        let mut g = Guest::new();
        g.code(pc0, &[movz_x0(11), SVC]);
        g.code(pc1, &[movz_x0(22), SVC]);
        let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        assert_eq!(g.run_at(&mut runner, pc0), 11);
        assert_eq!(g.run_at(&mut runner, pc1), 22);
        assert_eq!(space.source_block_count(&page0), 1);
        assert_eq!(space.source_block_count(&page1), 1);
        assert!(space.has_source_blocks(&page0));
        assert!(space.has_source_blocks(&page1));
        assert!(!space.has_source_blocks(&disjoint));
        for bad in &invalid_sources {
            assert!(!space.has_source_blocks(bad));
        }
        drop(runner);
        space.set_sources(&[page0, page1]);
    }

    // Reusing the pooled space with page1 unmapped parks page1's block during dbt_recheck.
    let mut g = Guest::new();
    g.code(pc0, &[movz_x0(11), SVC]);
    g.mmu.unmap(CODE + PAGE_SIZE, PAGE_SIZE).unwrap();
    let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
    space.trust(&[page0]);
    let mut runner = Dbt::attach(&space, 0).unwrap();
    assert_eq!(g.run_at(&mut runner, pc0), 11);
    assert!(space.has_source_blocks(&page0));
    assert_eq!(space.source_block_count(&page1), 0);
    assert!(space.has_source_blocks(&page1));

    // Invalidating live blocks and retiring parked blocks clear has_source_blocks.
    g.code(pc0, &[movz_x0(99), SVC]);
    runner.invalidate(&g.cpu, CODE, PAGE_SIZE);
    assert!(!space.has_source_blocks(&page0));
    assert!(space.has_source_blocks(&page1));
    space.retire_outside(&[page0]);
    assert!(!space.has_source_blocks(&page1));
}

#[test]
fn source_block_counts_and_large_has_source_blocks_match_single_queries() {
    let _guard = lock_pool();
    if !Dbt::is_supported() {
        return;
    }
    trim_dbt_pool();
    let page0 = DbtSource {
        start: CODE,
        len: PAGE_SIZE,
        id: [1, 1, 0, 1, PAGE_SIZE],
    };
    let page1 = DbtSource {
        start: CODE + PAGE_SIZE,
        len: PAGE_SIZE,
        id: [1, 2, 0, 1, PAGE_SIZE],
    };
    let both = DbtSource {
        start: CODE,
        len: PAGE_SIZE * 2,
        id: [1, 3, 0, 1, PAGE_SIZE * 2],
    };
    let disjoint = DbtSource {
        start: CODE + PAGE_SIZE * 8,
        len: PAGE_SIZE,
        id: [1, 4, 0, 1, PAGE_SIZE],
    };
    let large_hit = DbtSource {
        start: CODE,
        len: PAGE_SIZE * 300,
        id: [1, 5, 0, 1, PAGE_SIZE * 300],
    };
    let large_miss = DbtSource {
        start: CODE + PAGE_SIZE * 400,
        len: PAGE_SIZE * 300,
        id: [1, 6, 0, 1, PAGE_SIZE * 300],
    };
    let invalid = DbtSource { start: 0, ..page0 };

    let mut g = Guest::new();
    let pc0_a = CODE + 0x100;
    let pc0_b = CODE + 0x120;
    let pc1 = CODE + PAGE_SIZE + 0x100;
    g.code(pc0_a, &[movz_x0(1), SVC]);
    g.code(pc0_b, &[movz_x0(2), SVC]);
    g.code(pc1, &[movz_x0(3), SVC]);

    let key = 0x51a7_beef;
    {
        let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
        let mut runner = Dbt::attach(&space, 0).unwrap();
        assert_eq!(g.run_at(&mut runner, pc0_a), 1);
        assert_eq!(g.run_at(&mut runner, pc0_b), 2);
        assert_eq!(g.run_at(&mut runner, pc1), 3);

        assert!(space.source_block_counts(&[]).is_empty());
        // Sorted disjoint fast path.
        assert_eq!(
            space.source_block_counts(&[page0, page1, disjoint]),
            vec![2, 1, 0]
        );
        // Unsorted, overlapping, and invalid fallback path.
        assert_eq!(
            space.source_block_counts(&[both, invalid, page1, page0, disjoint]),
            vec![3, 0, 1, 2, 0]
        );
        // Exercise both bucket-scan (<= 256 pages) and linear-scan (> 256 pages) paths.
        assert!(space.has_source_blocks(&page0));
        assert!(!space.has_source_blocks(&disjoint));
        assert!(space.has_source_blocks(&large_hit));
        assert!(!space.has_source_blocks(&large_miss));

        drop(runner);
        space.set_sources(&[page0, page1]);
    }

    // Parked blocks are excluded from live counts but remain visible to has_source_blocks.
    let mut g_parked = Guest::new();
    g_parked.code(pc0_a, &[movz_x0(1), SVC]);
    g_parked.mmu.unmap(CODE + PAGE_SIZE, PAGE_SIZE).unwrap();
    let space = DbtSpace::new(key, DbtRegs::Default).unwrap();
    space.trust(&[page0]);
    let mut runner = Dbt::attach(&space, 0).unwrap();
    assert_eq!(g_parked.run_at(&mut runner, pc0_a), 1);
    assert_eq!(space.source_block_counts(&[page0, page1]), vec![2, 0]);
    assert!(space.has_source_blocks(&page1));
    assert!(space.has_source_blocks(&large_hit));
}
