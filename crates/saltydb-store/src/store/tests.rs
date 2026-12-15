use super::*;

/// A loader builds one run from cells in key order, holding a chunk at a
/// time; cells out of order start newer runs; later duplicates win.
#[test]
fn loader_streams_runs() {
    let n = LOAD_CHUNK * 2 + 1000;
    let caps = [4096usize, 4096];
    // The first dimension is the least significant part of a key.
    let cell = |i: usize| [(i % 4096) as ElementId, (i / 4096) as ElementId];
    let mut l = CellStore::loader(2, &caps);
    for i in 0..n {
        l.push_number(&cell(i), (i % 97 + 1) as f64);
    }
    let store = l.finish();
    assert_eq!(store.run_lengths(), vec![n]);
    for i in [0, 1, LOAD_CHUNK, n - 1] {
        assert_eq!(store.get_number(&cell(i)), (i % 97 + 1) as f64);
    }
    // Reversed: each chunk is a run of its own; a later duplicate wins.
    let mut l = CellStore::loader(2, &caps);
    for i in (0..n).rev() {
        l.push_number(&cell(i), 1.0);
    }
    l.push_number(&cell(5), 9.0);
    let store = l.finish();
    assert!(store.run_lengths().len() > 1);
    assert_eq!(store.get_number(&cell(5)), 9.0);
    assert_eq!(store.get_number(&cell(n - 1)), 1.0);
    let mut count = 0;
    store.for_each_number(|_, _| count += 1);
    assert_eq!(count, n);
}

/// Packed values decode bit for bit, whatever the mix of values.
#[test]
fn packed_values_round_trip() {
    let mut values: Vec<f64> = (0..300).map(|i| (i % 100 + 1) as f64).collect();
    values.extend((0..200).map(|i| i as f64 * 0.01 + 1234.5));
    values.extend([0.1, 0.2, 0.3, 1e-5, -0.0, 0.0, f64::NAN, f64::INFINITY, -1.5, 1e20, 123456789.1234, -7.25]);
    values.extend((0..130).map(|i| (i as f64).sqrt()));
    values.extend(std::iter::repeat_n(42.0, 128));
    values.extend((0..128).map(|i| -(i as f64) * 1000.0));
    let p = PackedValues::from_vec(values.clone());
    assert_eq!(p.len(), values.len());
    for (i, v) in values.iter().enumerate() {
        assert_eq!(p.get(i).to_bits(), v.to_bits(), "value {i}: {v}");
    }
    // Amounts from 1 to 100: 7 bits each, plus the block headers.
    let ints = PackedValues::from_vec(values[..256].to_vec());
    assert!(ints.bytes() < 256 * 8 / 6, "{} bytes for 256 amounts", ints.bytes());
}

#[test]
fn narrow_roundtrip_and_zero_removes() {
    let mut s = CellStore::new(3, &[4, 4, 4]);
    assert!(s.is_narrow());
    s.set_number(&[1, 2, 3], 5.5);
    assert_eq!(s.get_number(&[1, 2, 3]), 5.5);
    assert_eq!(s.get_number(&[3, 2, 1]), 0.0);
    s.set_number(&[1, 2, 3], 0.0);
    assert_eq!(s.numeric_len(), 0);
}

#[test]
fn repacks_when_dimension_grows() {
    let mut s = CellStore::new(2, &[2, 2]);
    s.set_number(&[1, 1], 1.0);
    s.set_text(&[0, 1], "x");
    s.set_number(&[100_000, 1], 2.0);
    assert!(s.is_narrow());
    assert_eq!(s.get_number(&[1, 1]), 1.0);
    assert_eq!(s.get_number(&[100_000, 1]), 2.0);
    assert_eq!(s.get_text(&[0, 1]), "x");
}

#[test]
fn wide_fallback() {
    // 5 dims * 31 bits > 128 => wide keys.
    let caps = [1 << 30; 5];
    let mut s = CellStore::new(5, &caps);
    assert!(!s.is_narrow());
    s.set_number(&[1, 2, 3, 4, 5], 7.0);
    assert_eq!(s.get_number(&[1, 2, 3, 4, 5]), 7.0);
    let mut n = 0;
    s.for_each_number(|k, v| {
        assert_eq!(k, &[1, 2, 3, 4, 5]);
        assert_eq!(v, 7.0);
        n += 1;
    });
    assert_eq!(n, 1);
}

#[test]
fn growth_into_wide() {
    let mut s = CellStore::new(5, &[16; 5]);
    s.set_number(&[1, 1, 1, 1, 1], 1.0);
    s.set_number(&[u32::MAX - 1, 1, 1, 1, u32::MAX - 1], 2.0);
    assert_eq!(s.get_number(&[1, 1, 1, 1, 1]), 1.0);
    assert_eq!(s.get_number(&[u32::MAX - 1, 1, 1, 1, u32::MAX - 1]), 2.0);
}

#[test]
fn views_as_of_a_version() {
    let mut s = CellStore::new(2, &[8, 8]);
    let mut u = PriorValues::default();
    s.set_number(&[1, 1], 1.0);
    s.set_text(&[2, 2], "a");
    // Version 1: change, delete and add cells.
    u.record(&[1, 1], 1, CellValue::Number(1.0));
    s.set_number(&[1, 1], 5.0);
    u.record(&[2, 2], 1, CellValue::String("a".into()));
    s.set_text(&[2, 2], "");
    u.record(&[3, 3], 1, CellValue::Number(0.0));
    s.set_number(&[3, 3], 7.0);
    // Version 2: change again.
    u.record(&[1, 1], 2, CellValue::Number(5.0));
    s.set_number(&[1, 1], 9.0);
    let at0 = StoreView::at(&s, &u, 0);
    assert_eq!((at0.get_number(&[1, 1]), at0.get_text(&[2, 2]), at0.get_number(&[3, 3])), (1.0, "a", 0.0));
    let mut cells = Vec::new();
    at0.for_each_number(|k, v| cells.push((k.to_vec(), v)));
    assert_eq!(cells, vec![(vec![1, 1], 1.0)]);
    let at1 = StoreView::at(&s, &u, 1);
    assert_eq!((at1.get_number(&[1, 1]), at1.get_text(&[2, 2]), at1.get_number(&[3, 3])), (5.0, "", 7.0));
    let mut sum = 0.0;
    at1.for_each_number(|_, v| sum += v);
    assert_eq!(sum, 12.0);
    assert_eq!(StoreView::at(&s, &u, 2).get_number(&[1, 1]), 9.0);
    u.prune(1);
    assert_eq!(u.len(), 1);
    assert_eq!(StoreView::at(&s, &u, 1).get_number(&[1, 1]), 5.0);
}

/// Random writes and removals through freezes and merges match a plain
/// map, for packed and wide keys.
/// Where a scan's time goes: unpacking keys, unpacking values, and the
/// The AVX2 kernels give the same bits as the portable loops, for every
/// width of keys and for values of every scale, sign and size.
#[test]
#[cfg(target_arch = "x86_64")]
fn wide_kernels_give_the_same_bits() {
    if !is_x86_feature_detected!("avx2") {
        return;
    }
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || {
        seed = crate::xorshift(seed);
        seed
    };
    // Keys: blocks of every difference width, a first key in the high
    // half, and a low half that carries.
    for w in 1..=64u32 {
        for first in [0u128, 1 << 40, u128::from(u64::MAX) - 5, (7u128 << 64) + (u128::from(u64::MAX) - 1000)] {
            let mut keys = vec![first];
            let mut at = first;
            let top = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
            for i in 0..(3 * BLOCK + 17) {
                let step = if i % 97 == 0 { top / 300 } else { rnd() % (top / 400 + 2) };
                at += u128::from(step) + 1;
                keys.push(at);
            }
            let packed = PackedKeys::from_sorted(keys.iter().copied());
            let (mut a, mut b) = ([0u128; BLOCK], [0u128; BLOCK]);
            for blk in 0..packed.fences.len() {
                wide::force(Some(true));
                let n = packed.decode_block(blk, &mut a);
                let m = packed.decode_block_plain(blk, &mut b);
                assert_eq!((n, &a[..n]), (m, &b[..m]), "keys, width {w}, block {blk}");
                assert_eq!(&a[..n], &keys[blk * BLOCK..blk * BLOCK + n]);
            }
        }
    }
    // Values: integers and decimals of every scale, both signs, small
    // and large (large ones stay with the portable loop).
    for scale in 0..5u32 {
        for magnitude in [1u64 << 3, 1 << 12, 1 << 24, 1 << 40, 1 << 49, 1 << 52, 1 << 60] {
            for negative in [false, true] {
                let pow = 10f64.powi(scale as i32);
                let values: Vec<f64> = (0..(2 * BLOCK + 9))
                    .map(|i| {
                        let x = (rnd() % magnitude) as f64 + if i % 5 == 0 { 0.0 } else { (rnd() % 10_000) as f64 };
                        let x = (x / pow * pow).round() / pow;
                        if negative && i % 3 != 0 {
                            -x
                        } else {
                            x
                        }
                    })
                    .collect();
                let packed = PackedValues::from_vec(values.clone());
                let (mut a, mut b) = ([0f64; BLOCK], [0f64; BLOCK]);
                for blk in 0..packed.blocks.len() {
                    wide::force(Some(true));
                    let n = packed.decode_block(blk, &mut a);
                    let m = packed.decode_block_plain(blk, &mut b);
                    assert_eq!(n, m);
                    for j in 0..n {
                        assert_eq!(
                            a[j].to_bits(),
                            b[j].to_bits(),
                            "values, scale {scale}, magnitude {magnitude}, block {blk}, value {j}"
                        );
                        assert_eq!(a[j].to_bits(), values[blk * BLOCK + j].to_bits());
                    }
                }
            }
        }
    }
    wide::force(None);
}

/// A scan of every cell of a store of one run and of seven, each too
/// large for its Bloom filter to stay in cache: what following the
/// newer runs costs per cell
/// (`cargo test --release -p saltydb-core --lib scan_over_runs -- --ignored --nocapture`).
#[test]
#[ignore = "measurement"]
fn scan_over_runs() {
    let caps = [4096usize, 4096, 64];
    let per_run = 2_000_000u64;
    for runs in [1u64, 3, 7] {
        let mut s = CellStore::new(3, &caps);
        let mut seed = 5u64;
        let mut rnd = |m: u64| {
            seed = crate::xorshift(seed);
            seed % m
        };
        for _ in 0..runs {
            // Each run built in a store of its own, then moved here.
            let mut part = CellStore::new(3, &caps);
            for _ in 0..per_run * 7 / runs {
                let k = [rnd(4000) as ElementId, rnd(4000) as ElementId, rnd(60) as ElementId];
                part.set_number(&k, (rnd(100_000) + 1) as f64 / 100.0);
            }
            part.freeze_full();
            while let Some(job) = part.merge_job(true) {
                let run = job.run();
                part.complete_merge(job, run);
            }
            assert_eq!(part.runs.len(), 1);
            s.runs.push(part.runs.remove(0));
        }
        let region = vec![None, None, Some((0..60).collect::<Vec<ElementId>>())];
        let mut best = std::time::Duration::MAX;
        let mut seen = 0usize;
        // The same cells as the merge of the runs gives (the newest
        // value of each): their number and a sum weighted by the key.
        let weigh = |k: &[ElementId], v: f64| v * f64::from(k[0] % 7 + k[1] % 5 + k[2]);
        let (mut merged, mut want) = (0usize, 0.0);
        s.for_each_number(|k, v| {
            merged += 1;
            want += weigh(k, v);
        });
        for _ in 0..5 {
            let t = std::time::Instant::now();
            seen = 0;
            let mut sum = 0.0;
            s.for_each_number_in(&region, |k, v| {
                seen += 1;
                sum += weigh(k, v);
            });
            best = best.min(t.elapsed());
            assert_eq!(seen, merged);
            assert!((sum - want).abs() <= want.abs() * 1e-9, "{sum} {want}");
        }
        let stored: usize = s.runs.iter().map(|r| r.len()).sum();
        println!(
            "{runs} runs {:?}: {stored} stored, {seen} visited in {best:?} ({:.1} ns per stored cell)",
            s.run_lengths(),
            best.as_nanos() as f64 / stored as f64
        );
    }
}

/// whole visit (`cargo test --release -p saltydb-core --lib scan_parts -- --ignored --nocapture`).
#[test]
#[ignore = "measurement"]
fn scan_parts() {
    let caps = [4096usize, 4096, 64];
    let mut s = CellStore::new(3, &caps);
    let mut seed = 5u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        seed % m
    };
    let n = 4_000_000u64;
    for _ in 0..n {
        let k = [rnd(4000) as ElementId, rnd(4000) as ElementId, rnd(60) as ElementId];
        s.set_number(&k, (rnd(100_000) + 1) as f64 / 100.0);
    }
    while let Some(job) = s.merge_job(true) {
        let run = job.run();
        s.complete_merge(job, run);
    }
    println!("runs {:?}", s.run_lengths());
    let cells = s.numeric_len() as f64;
    for round in 0..3 {
        let t = std::time::Instant::now();
        let (mut keys, mut check) = (0usize, 0u128);
        for run in &s.runs {
            if let RunKeys::Narrow(p) = &run.keys {
                let mut out = [0u128; BLOCK];
                for b in 0..p.fences.len() {
                    let got = p.decode_block(b, &mut out);
                    keys += got;
                    check = check.wrapping_add(out[got - 1]);
                }
            }
        }
        let t_keys = t.elapsed();
        let t = std::time::Instant::now();
        let mut total = 0.0f64;
        for run in &s.runs {
            let mut out = [0f64; BLOCK];
            for b in 0..run.values.blocks.len() {
                let got = run.values.decode_block(b, &mut out);
                for v in &out[..got] {
                    total += v;
                }
            }
        }
        let t_values = t.elapsed();
        let t = std::time::Instant::now();
        let mut sum = 0.0;
        s.for_each_number(|k, v| sum += v * f64::from(k[2] & 1));
        let t_visit = t.elapsed();
        // The floor: both blocks unpacked, one field tested against a
        // bitset, the value added. No ranges, no visitor, no ids.
        let t = std::time::Instant::now();
        let (mut floor, bits) = (0.0f64, [u64::MAX; 64]);
        let codec = s.codec.as_ref().expect("narrow");
        let (shift, field) = (u32::from(codec.shifts[2]), (1u128 << codec.bits[2]) - 1);
        for run in &s.runs {
            let RunKeys::Narrow(p) = &run.keys else { continue };
            let (mut kbuf, mut vbuf) = ([0u128; BLOCK], [0f64; BLOCK]);
            for b in 0..p.fences.len() {
                let n = p.decode_block(b, &mut kbuf);
                run.values.decode_block(b, &mut vbuf);
                for j in 0..n {
                    let e = ((kbuf[j] >> shift) & field) as usize;
                    if bits[e / 64] & (1 << (e % 64)) != 0 {
                        floor += vbuf[j];
                    }
                }
            }
        }
        println!(
            "  bare loop (unpack, test one field, add): {:.2} ns per cell ({floor})",
            t.elapsed().as_nanos() as f64 / cells
        );
        for (label, region) in [
            ("every cell through a region", vec![None, None, Some((0..60).collect::<Vec<ElementId>>())]),
            ("half of the first position", vec![Some((0..2000).collect()), None, None]),
            ("one in sixty of the last position", vec![None, None, Some(vec![7])]),
            ("half of the middle position", vec![None, Some((0..4000).step_by(2).collect()), None]),
        ] {
            let t = std::time::Instant::now();
            let (mut sum, mut seen) = (0.0, 0u64);
            s.for_each_number_in(&region, |_, v| {
                sum += v;
                seen += 1;
            });
            println!(
                "  {label}: {:.2} ns per cell visited ({seen} cells, {:.2} ns per stored cell, {sum})",
                t.elapsed().as_nanos() as f64 / seen as f64,
                t.elapsed().as_nanos() as f64 / cells
            );
        }
        println!(
            "round {round}: keys {:.2} ns each ({keys} keys, {check}), values {:.2} ns each ({total}), whole visit {:.2} ns per cell ({sum})",
            t_keys.as_nanos() as f64 / cells,
            t_values.as_nanos() as f64 / cells,
            t_visit.as_nanos() as f64 / cells
        );
    }
}

/// Candidate unpacking kernels against the current ones, on the keys and
/// values of a 4M-cell run: mean and standard deviation over repeated
/// passes, and how sure the difference is
/// (`cargo test --release -p saltydb-core --lib decode_kernels -- --ignored --nocapture`).
#[test]
#[ignore = "measurement"]
fn decode_kernels() {
    fn bytes_of(words: &[u64]) -> &[u8] {
        // SAFETY: any u64 slice is readable as bytes.
        unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) }
    }
    /// Keys of width <= 56: one unaligned 8-byte load per key.
    fn keys_unaligned(words: &[u64], start: u64, w: u32, first: u128, out: &mut [u128]) {
        let bytes = bytes_of(words);
        let mask = (1u64 << w) - 1;
        for (j, o) in out.iter_mut().enumerate() {
            let pos = start + j as u64 * u64::from(w);
            let p = (pos >> 3) as usize;
            let v = if p + 8 <= bytes.len() {
                (u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap()) >> (pos & 7)) & mask
            } else {
                read_u64(words, pos, w)
            };
            *o = first + u128::from(v);
        }
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn keys_avx2(words: &[u64], start: u64, w: u32, first: u128, out: &mut [u128]) {
        use std::arch::x86_64::*;
        let bytes = bytes_of(words);
        let n = out.len();
        let mask = _mm256_set1_epi64x(((1u64 << w) - 1) as i64);
        let seven = _mm256_set1_epi64x(7);
        let step = _mm256_set1_epi64x(4 * i64::from(w));
        let mut pos = _mm256_set_epi64x(
            (start + 3 * u64::from(w)) as i64,
            (start + 2 * u64::from(w)) as i64,
            (start + u64::from(w)) as i64,
            start as i64,
        );
        let (first_lo, first_hi) =
            (_mm256_set1_epi64x(first as u64 as i64), _mm256_set1_epi64x((first >> 64) as u64 as i64));
        let sign = _mm256_set1_epi64x(i64::MIN);
        let flo = _mm256_xor_si256(first_lo, sign);
        // Whole groups of four whose loads stay inside the words.
        let safe = (bytes.len().saturating_sub(8) as u64 * 8).saturating_sub(start) / u64::from(w).max(1);
        let groups = (n.min(safe as usize)) / 4;
        let dst = out.as_mut_ptr().cast::<__m256i>();
        for g in 0..groups {
            let idx = _mm256_srli_epi64(pos, 3);
            let raw = _mm256_i64gather_epi64(bytes.as_ptr().cast::<i64>(), idx, 1);
            let v = _mm256_and_si256(_mm256_srlv_epi64(raw, _mm256_and_si256(pos, seven)), mask);
            let lo = _mm256_add_epi64(first_lo, v);
            // Carry into the high half where the low half wrapped.
            let carry = _mm256_cmpgt_epi64(flo, _mm256_xor_si256(lo, sign));
            let hi = _mm256_sub_epi64(first_hi, carry);
            let a = _mm256_unpacklo_epi64(lo, hi);
            let b = _mm256_unpackhi_epi64(lo, hi);
            _mm256_storeu_si256(dst.add(g * 2), _mm256_permute2x128_si256(a, b, 0x20));
            _mm256_storeu_si256(dst.add(g * 2 + 1), _mm256_permute2x128_si256(a, b, 0x31));
            pos = _mm256_add_epi64(pos, step);
        }
        for (j, o) in out.iter_mut().enumerate().skip(groups * 4) {
            *o = first + u128::from(read_u64(words, start + j as u64 * u64::from(w), w));
        }
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn load4(bytes: &[u8], pos: u64, w: u64) -> std::arch::x86_64::__m256i {
        use std::arch::x86_64::*;
        let at = |k: u64| {
            let p = pos + k * w;
            (bytes.as_ptr().add((p >> 3) as usize).cast::<u64>().read_unaligned() >> (p & 7)) as i64
        };
        _mm256_set_epi64x(at(3), at(2), at(1), at(0))
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn keys_avx2_loads(words: &[u64], start: u64, w: u32, first: u128, out: &mut [u128]) {
        use std::arch::x86_64::*;
        let bytes = bytes_of(words);
        let n = out.len();
        let mask = _mm256_set1_epi64x(((1u64 << w) - 1) as i64);
        let (first_lo, first_hi) =
            (_mm256_set1_epi64x(first as u64 as i64), _mm256_set1_epi64x((first >> 64) as u64 as i64));
        let sign = _mm256_set1_epi64x(i64::MIN);
        let flo = _mm256_xor_si256(first_lo, sign);
        let safe = (bytes.len().saturating_sub(8) as u64 * 8).saturating_sub(start) / u64::from(w).max(1);
        let groups = (n.min(safe as usize)) / 4;
        let dst = out.as_mut_ptr().cast::<__m256i>();
        for g in 0..groups {
            let v = _mm256_and_si256(load4(bytes, start + (g as u64 * 4) * u64::from(w), u64::from(w)), mask);
            let lo = _mm256_add_epi64(first_lo, v);
            let carry = _mm256_cmpgt_epi64(flo, _mm256_xor_si256(lo, sign));
            let hi = _mm256_sub_epi64(first_hi, carry);
            let a = _mm256_unpacklo_epi64(lo, hi);
            let b = _mm256_unpackhi_epi64(lo, hi);
            _mm256_storeu_si256(dst.add(g * 2), _mm256_permute2x128_si256(a, b, 0x20));
            _mm256_storeu_si256(dst.add(g * 2 + 1), _mm256_permute2x128_si256(a, b, 0x31));
        }
        for (j, o) in out.iter_mut().enumerate().skip(groups * 4) {
            *o = first + u128::from(read_u64(words, start + j as u64 * u64::from(w), w));
        }
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn values_avx2_loads(words: &[u64], blk: ValueBlock, out: &mut [f64]) {
        use std::arch::x86_64::*;
        let bytes = bytes_of(words);
        let w = u32::from(blk.width);
        let n = out.len();
        let mask = _mm256_set1_epi64x(((1u64 << w) - 1) as i64);
        let base = _mm256_set1_epi64x(blk.base);
        let magic_i = _mm256_set1_epi64x(0x4338_0000_0000_0000);
        let magic_d = _mm256_set1_pd(6_755_399_441_055_744.0);
        let pow = _mm256_set1_pd(pow10(blk.scale));
        let safe = (bytes.len().saturating_sub(8) as u64 * 8).saturating_sub(blk.start) / u64::from(w).max(1);
        let groups = n.min(safe as usize) / 4;
        for g in 0..groups {
            let off = _mm256_and_si256(load4(bytes, blk.start + (g as u64 * 4) * u64::from(w), u64::from(w)), mask);
            let x = _mm256_add_epi64(base, off);
            let d = _mm256_sub_pd(_mm256_castsi256_pd(_mm256_add_epi64(x, magic_i)), magic_d);
            let v = if blk.scale == 0 { d } else { _mm256_div_pd(d, pow) };
            _mm256_storeu_pd(out.as_mut_ptr().add(g * 4), v);
        }
        for (j, o) in out.iter_mut().enumerate().skip(groups * 4) {
            let off = read_u64(words, blk.start + j as u64 * u64::from(w), w) as i64;
            let x = (blk.base + off) as f64;
            *o = if blk.scale == 0 { x } else { x / pow10(blk.scale) };
        }
    }
    /// Values: integers out with unaligned loads, then one pass that
    /// converts and divides (the divide is the same operation, so the
    /// results are the same bits).
    fn values_two_pass(words: &[u64], blk: ValueBlock, out: &mut [f64]) {
        let bytes = bytes_of(words);
        let w = u32::from(blk.width);
        let mask = if w == 0 { 0 } else { (1u64 << w) - 1 };
        let mut ints = [0i64; BLOCK];
        for (j, o) in ints[..out.len()].iter_mut().enumerate() {
            let pos = blk.start + j as u64 * u64::from(w);
            let p = (pos >> 3) as usize;
            let off = if w == 0 {
                0
            } else if p + 8 <= bytes.len() {
                (u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap()) >> (pos & 7)) & mask
            } else {
                read_u64(words, pos, w)
            };
            *o = blk.base + off as i64;
        }
        if blk.scale == 0 {
            for (o, i) in out.iter_mut().zip(&ints) {
                *o = *i as f64;
            }
        } else {
            let pow = pow10(blk.scale);
            for (o, i) in out.iter_mut().zip(&ints) {
                *o = *i as f64 / pow;
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn values_avx2(words: &[u64], blk: ValueBlock, out: &mut [f64]) {
        use std::arch::x86_64::*;
        let bytes = bytes_of(words);
        let w = u32::from(blk.width);
        let n = out.len();
        let mask = _mm256_set1_epi64x(((1u64 << w) - 1) as i64);
        let seven = _mm256_set1_epi64x(7);
        let step = _mm256_set1_epi64x(4 * i64::from(w));
        let mut pos = _mm256_set_epi64x(
            (blk.start + 3 * u64::from(w)) as i64,
            (blk.start + 2 * u64::from(w)) as i64,
            (blk.start + u64::from(w)) as i64,
            blk.start as i64,
        );
        let base = _mm256_set1_epi64x(blk.base);
        // Integers below 2^51 in size become doubles by the magic
        // number 2^52 + 2^51 (exact).
        let magic_i = _mm256_set1_epi64x(0x4338_0000_0000_0000);
        let magic_d = _mm256_set1_pd(6_755_399_441_055_744.0);
        let pow = _mm256_set1_pd(pow10(blk.scale));
        let safe = (bytes.len().saturating_sub(8) as u64 * 8).saturating_sub(blk.start) / u64::from(w).max(1);
        let groups = n.min(safe as usize) / 4;
        for g in 0..groups {
            let idx = _mm256_srli_epi64(pos, 3);
            let raw = _mm256_i64gather_epi64(bytes.as_ptr().cast::<i64>(), idx, 1);
            let off = _mm256_and_si256(_mm256_srlv_epi64(raw, _mm256_and_si256(pos, seven)), mask);
            let x = _mm256_add_epi64(base, off);
            let d = _mm256_sub_pd(_mm256_castsi256_pd(_mm256_add_epi64(x, magic_i)), magic_d);
            let v = if blk.scale == 0 { d } else { _mm256_div_pd(d, pow) };
            _mm256_storeu_pd(out.as_mut_ptr().add(g * 4), v);
            pos = _mm256_add_epi64(pos, step);
        }
        for (j, o) in out.iter_mut().enumerate().skip(groups * 4) {
            let off = read_u64(words, blk.start + j as u64 * u64::from(w), w) as i64;
            let x = (blk.base + off) as f64;
            *o = if blk.scale == 0 { x } else { x / pow10(blk.scale) };
        }
    }

    let caps = [4096usize, 4096, 64];
    let mut s = CellStore::new(3, &caps);
    let mut seed = 5u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        seed % m
    };
    for _ in 0..4_000_000u64 {
        let k = [rnd(4000) as ElementId, rnd(4000) as ElementId, rnd(60) as ElementId];
        s.set_number(&k, (rnd(100_000) + 1) as f64 / 100.0);
    }
    while let Some(job) = s.merge_job(true) {
        let run = job.run();
        s.complete_merge(job, run);
    }
    let run = s.runs[0].clone();
    let RunKeys::Narrow(keys) = &run.keys else { panic!("narrow keys expected") };
    let cells = keys.len() as f64;
    let widths: std::collections::BTreeMap<u8, usize> = keys.widths.iter().fold(Default::default(), |mut m, w| {
        *m.entry(*w).or_default() += 1;
        m
    });
    let vwidths: std::collections::BTreeMap<(u8, u8), usize> =
        run.values.blocks.iter().fold(Default::default(), |mut m, b| {
            *m.entry((b.width, b.scale)).or_default() += 1;
            m
        });
    println!("{} cells; key widths {widths:?}; value (width, scale) {vwidths:?}", keys.len());
    let block_len = |b: usize| if b + 1 == keys.fences.len() { keys.len - b * BLOCK } else { BLOCK };

    // Mean and standard deviation of ns per element over the passes.
    fn stats(samples: &[f64]) -> (f64, f64) {
        let n = samples.len() as f64;
        let mean = samples.iter().sum::<f64>() / n;
        let var = samples.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
        (mean, var.sqrt())
    }
    let passes = 40;
    let time = |f: &mut dyn FnMut() -> u128| -> ((f64, f64), u128) {
        let mut samples = Vec::with_capacity(passes);
        let mut check = 0;
        for _ in 0..passes {
            let t = std::time::Instant::now();
            check = f();
            samples.push(t.elapsed().as_nanos() as f64 / cells);
        }
        (stats(&samples), check)
    };
    let report = |label: &str, base: (f64, f64), other: (f64, f64)| {
        // Welch's t for the difference of the two means.
        let se = (base.1.powi(2) / passes as f64 + other.1.powi(2) / passes as f64).sqrt();
        println!(
            "  {label}: {:.3} ± {:.3} ns ({:.2}x, {:.1} standard errors from the current kernel)",
            other.0,
            other.1,
            base.0 / other.0,
            (base.0 - other.0) / se
        );
    };

    // Keys.
    let mut out = [0u128; BLOCK];
    let (k_now, c0) = time(&mut || {
        let mut check = 0u128;
        for b in 0..keys.fences.len() {
            let n = keys.decode_block_plain(b, &mut out);
            check = check.wrapping_add(out[n - 1]).wrapping_add(out[n / 2]);
        }
        check
    });
    println!("keys, current: {:.3} ± {:.3} ns", k_now.0, k_now.1);
    let (k_un, c1) = time(&mut || {
        let mut check = 0u128;
        for b in 0..keys.fences.len() {
            let (n, w) = (block_len(b), u32::from(keys.widths[b]));
            if w == 0 || w > 56 {
                keys.decode_block_plain(b, &mut out);
            } else {
                keys_unaligned(&keys.words, keys.starts[b], w, keys.fences[b], &mut out[..n]);
            }
            check = check.wrapping_add(out[n - 1]).wrapping_add(out[n / 2]);
        }
        check
    });
    assert_eq!(c0, c1);
    report("unaligned loads (scalar)", k_now, k_un);
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        let (k_avx, c2) = time(&mut || {
            let mut check = 0u128;
            for b in 0..keys.fences.len() {
                let (n, w) = (block_len(b), u32::from(keys.widths[b]));
                if w == 0 || w > 56 {
                    keys.decode_block_plain(b, &mut out);
                } else {
                    // SAFETY: AVX2 was detected.
                    unsafe { keys_avx2(&keys.words, keys.starts[b], w, keys.fences[b], &mut out[..n]) };
                }
                check = check.wrapping_add(out[n - 1]).wrapping_add(out[n / 2]);
            }
            check
        });
        assert_eq!(c0, c2);
        report("AVX2 gather and variable shift", k_now, k_avx);
        let (k_loads, c3) = time(&mut || {
            let mut check = 0u128;
            for b in 0..keys.fences.len() {
                let (n, w) = (block_len(b), u32::from(keys.widths[b]));
                if w == 0 || w > 56 {
                    keys.decode_block_plain(b, &mut out);
                } else {
                    // SAFETY: AVX2 was detected.
                    unsafe { keys_avx2_loads(&keys.words, keys.starts[b], w, keys.fences[b], &mut out[..n]) };
                }
                check = check.wrapping_add(out[n - 1]).wrapping_add(out[n / 2]);
            }
            check
        });
        assert_eq!(c0, c3);
        report("AVX2 with four plain loads (no gather)", k_now, k_loads);
    }

    // Values.
    let values = &run.values;
    let mut vout = [0f64; BLOCK];
    let vlen = |b: usize| (values.len - b * BLOCK).min(BLOCK);
    let (v_now, d0) = time(&mut || {
        let mut check = 0u128;
        for b in 0..values.blocks.len() {
            let n = values.decode_block_plain(b, &mut vout);
            check =
                check.wrapping_add(u128::from(vout[n - 1].to_bits())).wrapping_add(u128::from(vout[n / 2].to_bits()));
        }
        check
    });
    println!("values, current: {:.3} ± {:.3} ns", v_now.0, v_now.1);
    let (v_two, d1) = time(&mut || {
        let mut check = 0u128;
        for b in 0..values.blocks.len() {
            let (n, blk) = (vlen(b), values.blocks[b]);
            if blk.width == RAW || blk.width > 56 {
                values.decode_block_plain(b, &mut vout);
            } else {
                values_two_pass(&values.words, blk, &mut vout[..n]);
            }
            check =
                check.wrapping_add(u128::from(vout[n - 1].to_bits())).wrapping_add(u128::from(vout[n / 2].to_bits()));
        }
        check
    });
    assert_eq!(d0, d1);
    report("unaligned loads, then convert and divide (scalar)", v_now, v_two);
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        let (v_avx, d2) = time(&mut || {
            let mut check = 0u128;
            for b in 0..values.blocks.len() {
                let (n, blk) = (vlen(b), values.blocks[b]);
                let small = blk.base.unsigned_abs() < (1 << 50) && blk.width <= 50;
                if blk.width == RAW || blk.width == 0 || blk.width > 56 || !small {
                    values.decode_block_plain(b, &mut vout);
                } else {
                    // SAFETY: AVX2 was detected.
                    unsafe { values_avx2(&values.words, blk, &mut vout[..n]) };
                }
                check = check
                    .wrapping_add(u128::from(vout[n - 1].to_bits()))
                    .wrapping_add(u128::from(vout[n / 2].to_bits()));
            }
            check
        });
        assert_eq!(d0, d2);
        report("AVX2 gather, shift, convert and divide", v_now, v_avx);
        let (v_loads, d3) = time(&mut || {
            let mut check = 0u128;
            for b in 0..values.blocks.len() {
                let (n, blk) = (vlen(b), values.blocks[b]);
                let small = blk.base.unsigned_abs() < (1 << 50) && blk.width <= 50;
                if blk.width == RAW || blk.width == 0 || blk.width > 56 || !small {
                    values.decode_block_plain(b, &mut vout);
                } else {
                    // SAFETY: AVX2 was detected.
                    unsafe { values_avx2_loads(&values.words, blk, &mut vout[..n]) };
                }
                check = check
                    .wrapping_add(u128::from(vout[n - 1].to_bits()))
                    .wrapping_add(u128::from(vout[n / 2].to_bits()));
            }
            check
        });
        assert_eq!(d0, d3);
        report("AVX2 with four plain loads (no gather)", v_now, v_loads);
    }
}

#[test]
fn runs_and_merges_match_a_map() {
    for caps in [vec![64usize, 64, 64], vec![1 << 30; 5]] {
        let n = caps.len();
        let mut s = CellStore::new(n, &caps);
        let mut model: std::collections::HashMap<Vec<ElementId>, f64> = std::collections::HashMap::new();
        let mut seed = 7u64;
        let mut rnd = |m: u64| {
            seed = crate::xorshift(seed);
            seed % m
        };
        for step in 0..400_000u64 {
            let k: Vec<ElementId> = (0..n).map(|_| rnd(40) as ElementId).collect();
            let v = if rnd(5) == 0 { 0.0 } else { (rnd(100) + 1) as f64 };
            s.set_number(&k, v);
            if v == 0.0 {
                model.remove(&k);
            } else {
                model.insert(k, v);
            }
            if step % 1000 == 0 {
                // Merges done outside a lock would interleave like this.
                if let Some(job) = s.merge_job(false) {
                    let run = job.run();
                    s.complete_merge(job, run);
                }
            }
        }
        assert!(s.run_lengths().len() <= MAX_RUNS + 1, "runs {:?}", s.run_lengths());
        assert_eq!(s.numeric_len(), model.len());
        for (k, v) in &model {
            assert_eq!(s.get_number(k), *v);
        }
        let mut seen = 0;
        s.for_each_number(|k, v| {
            assert_eq!(model.get(k), Some(&v), "{k:?}");
            seen += 1;
        });
        assert_eq!(seen, model.len());
        // Region scans see exactly the cells inside.
        let mut region: Vec<Option<Vec<ElementId>>> = vec![None; n];
        region[0] = Some(vec![1, 2, 3, 9]);
        region[n - 1] = Some(vec![0, 5, 6, 7, 8, 30]);
        let inside = |k: &[ElementId]| k.iter().zip(&region).all(|(e, r)| r.as_ref().is_none_or(|ids| ids.contains(e)));
        let mut got: Vec<(Vec<ElementId>, f64)> = Vec::new();
        s.for_each_number_in(&region, |k, v| got.push((k.to_vec(), v)));
        let mut want: Vec<(Vec<ElementId>, f64)> =
            model.iter().filter(|(k, _)| inside(k)).map(|(k, v)| (k.clone(), *v)).collect();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        want.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, want);
        // The parallel parts together visit the same cells, once each.
        let mut parts: Vec<(Vec<ElementId>, f64)> = Vec::new();
        for t in s.scan_tasks(7, &region) {
            s.scan_task(t, &region, &mut |k, v| parts.push((k.to_vec(), v)));
        }
        parts.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(parts, want);
        s.compact();
        let before = s.numeric_len();
        assert!(s.purge(0, &[1, 2, 3]) > 0);
        model.retain(|k, _| ![1, 2, 3].contains(&k[0]));
        assert_eq!(s.numeric_len(), model.len());
        assert!(before > s.numeric_len());
        for (k, v) in &model {
            assert_eq!(s.get_number(k), *v);
        }
    }
}

#[test]
fn packed_keys_roundtrip() {
    let mut seed = 3u64;
    let mut keys: Vec<u128> = (0..10_000)
        .map(|i| {
            seed = crate::xorshift(seed);
            // Mixed spans: some blocks dense, some huge.
            if i % 3000 < 200 {
                i as u128
            } else {
                ((seed as u128) << (i % 70)) | i as u128
            }
        })
        .collect();
    keys.push(u128::MAX);
    keys.sort_unstable();
    keys.dedup();
    let p = PackedKeys::from_sorted(keys.iter().copied());
    assert_eq!(p.len(), keys.len());
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(p.get(i), *k);
        assert_eq!(p.find(*k), Some(i));
        if *k > 0 && (i == 0 || keys[i - 1] != k - 1) {
            assert_eq!(p.find(k - 1), None);
        }
    }
    assert_eq!(p.partition_point(0, keys.len(), |k| k < keys[500]), 500);
}

#[test]
fn run_frames_round_trip_runs_and_layers() {
    // A store with runs (built by a loader), then overwrites and
    // removals in the hash map layers over them.
    let mut l = CellStore::loader(3, &[1000, 100, 50]);
    let mut seed = 3u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        seed >> 11
    };
    for _ in 0..200_000 {
        let k = [(next() % 1000) as ElementId, (next() % 100) as ElementId, (next() % 50) as ElementId];
        l.push_number(&k, ((next() % 1000) as f64 + 1.0) / 4.0);
    }
    let mut s = l.finish();
    assert!(!s.runs.is_empty());
    for i in 0..5000 {
        let k = [(i * 7 % 1000) as ElementId, (i % 100) as ElementId, (i * 3 % 50) as ElementId];
        s.set_number(&k, if i % 3 == 0 { 0.0 } else { i as f64 * 1.5 });
    }
    let mut expect: Vec<(Vec<ElementId>, f64)> = Vec::new();
    s.for_each_number(|k, v| expect.push((k.to_vec(), v)));
    expect.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(expect.len(), s.numeric_len());
    // Through frames into a new loader, as an image does it.
    let mut l = CellStore::loader(3, &[1000, 100, 50]);
    let mut frames = 0;
    assert!(s
        .run_frames(|f| {
            frames += 1;
            l.push_run_frame(f)
        })
        .unwrap());
    assert!(frames >= s.runs.len());
    s.for_each_layer_number(|k, v| if v == 0.0 { l.push_removal(k) } else { l.push_number(k, v) });
    let t = l.finish();
    let mut got: Vec<(Vec<ElementId>, f64)> = Vec::new();
    t.for_each_number(|k, v| got.push((k.to_vec(), v)));
    got.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(got, expect);
    assert_eq!(t.numeric_len(), s.numeric_len());
    for (k, v) in expect.iter().take(2000) {
        assert_eq!(t.get_number(k), *v);
    }
    // A region scan over the loaded store (zone maps rebuilt).
    let region = vec![None, None, Some(vec![3 as ElementId, 4])];
    let (mut a, mut b) = (0.0, 0.0);
    s.for_each_number_in(&region, |_, v| a += v);
    t.for_each_number_in(&region, |_, v| b += v);
    assert_eq!(a, b);
    // Loading under another layout decodes the frames.
    let mut l = CellStore::loader(3, &[5000, 100, 50]);
    s.run_frames(|f| l.push_run_frame(f)).unwrap();
    s.for_each_layer_number(|k, v| if v == 0.0 { l.push_removal(k) } else { l.push_number(k, v) });
    let u = l.finish();
    let mut got: Vec<(Vec<ElementId>, f64)> = Vec::new();
    u.for_each_number(|k, v| got.push((k.to_vec(), v)));
    got.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(got, expect);
}

/// A store whose keys fit in 128 bits only without room to grow packs
/// them all the same, holds its cells through growth of a position
/// (repacked) and past what fits at all (unpacked from then on).
#[test]
fn keys_are_packed_without_room_to_grow_when_they_only_fit_so() {
    // Twelve positions of 1,000 ids: 10 bits each, 120 in all; with
    // room to grow they would take 11 each, 132.
    let caps = vec![1000usize; 12];
    let mut s = CellStore::new(12, &caps);
    assert!(s.codec.is_some(), "packed");
    let key = |i: u32| -> Vec<ElementId> { (0..12u32).map(|p| (i * (p + 3) + p) % 1000).collect() };
    for i in 0..500 {
        s.set_number(&key(i), f64::from(i) + 1.0);
    }
    s.freeze_full();
    for i in 0..500 {
        assert_eq!(s.get_number(&key(i)), f64::from(i) + 1.0);
    }
    // One position grows past its bits: 11 there, 121 in all.
    let mut grown = key(1);
    grown[4] = 1500;
    s.set_number(&grown, 9.0);
    assert!(s.codec.is_some(), "still packed");
    assert_eq!((s.get_number(&grown), s.get_number(&key(7)), s.numeric_len()), (9.0, 8.0, 501));
    // Every position grows: 12 x 11 bits do not fit.
    let wide: Vec<ElementId> = vec![1500; 12];
    s.set_number(&wide, 3.0);
    assert!(s.codec.is_none(), "unpacked");
    assert_eq!(
        (s.get_number(&wide), s.get_number(&grown), s.get_number(&key(499)), s.numeric_len()),
        (3.0, 9.0, 500.0, 502)
    );
}

/// Filters take the bits asked for per key, not up to twice as many,
/// at sizes that are no power of two; they hold every key put in, and
/// let few others through.
#[test]
fn filters_are_sized_to_their_keys() {
    for keys in [1000usize, 70_000, 300_000] {
        let mut bits = vec![0u64; bloom_words(keys * 10)];
        assert!(
            bits.len() * 64 >= keys * 10 && bits.len() * 64 < keys * 10 + 64 * BLOOM_BLOCK_WORDS,
            "{keys}: {} bits",
            bits.len() * 64
        );
        let hash = |i: usize| key_hash(Key::Narrow(i as u128 * 0x9E37_79B9 + 17));
        for i in 0..keys {
            bloom_insert(&mut bits, hash(i));
        }
        assert!((0..keys).all(|i| bloom_may_contain(&bits, hash(i))));
        let passed = (keys..keys * 11).filter(|i| bloom_may_contain(&bits, hash(*i))).count();
        assert!(passed * 100 < keys * 10 * 5, "{keys} keys: {passed} of {} others passed", keys * 10);
    }
    // A store: the key filter at 12 bits per key, its run at 10.
    let mut s = CellStore::new(3, &[4096, 4096, 16]);
    for i in 0..200_000u32 {
        s.set_number(&[i % 4000, (i / 4000) * 37 % 4000, i % 7], f64::from(i) + 1.0);
    }
    s.freeze_full();
    while let Some(job) = s.merge_job(true) {
        let run = job.run();
        s.complete_merge(job, run);
    }
    let cells = s.numeric_len();
    let run_bits: usize = s.runs.iter().map(|r| r.bloom.len() * 64).sum();
    assert!(run_bits <= cells * 10 + 64 * BLOOM_BLOCK_WORDS * s.runs.len(), "{run_bits} bits for {cells} cells");
    for i in (0..200_000u32).step_by(997) {
        assert_eq!(s.get_number(&[i % 4000, (i / 4000) * 37 % 4000, i % 7]), f64::from(i) + 1.0);
    }
}

/// A dimension that outgrows its bits: the store's runs, its buffer
/// and its strings are packed anew as they stand, and hold the same
/// cells (newer values over older, removed cells removed) for reads,
/// scans and further writes and merges.
#[test]
fn widening_a_field_keeps_runs_and_cells() {
    type Model = std::collections::HashMap<Vec<ElementId>, f64>;
    let mut s = CellStore::new(3, &[40, 40, 8]);
    let mut model = Model::new();
    let mut seed = 9u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        (seed % m) as ElementId
    };
    // Three runs (later ones overwrite and remove cells of earlier
    // ones), then a buffer on top, and strings.
    for round in 0..4 {
        for _ in 0..3000 {
            let k = vec![rnd(70), rnd(70), rnd(12)];
            let v = if round > 0 && rnd(4) == 0 { 0.0 } else { f64::from(rnd(1000)) + 0.5 };
            s.set_number(&k, v);
            if v == 0.0 {
                model.remove(&k);
            } else {
                model.insert(k, v);
            }
        }
        if round < 3 {
            s.freeze();
        }
    }
    s.set_text(&[1, 2, 3], "one");
    s.set_text(&[60, 61, 11], "two");
    let runs = s.run_lengths();
    assert!(runs.len() >= 3, "{runs:?}");
    let bits = s.codec.as_ref().unwrap().bits.clone();
    // An id past the first position's bits.
    let big = vec![(1 << bits[0]) + 5, 3, 2];
    s.set_number(&big, 77.0);
    model.insert(big.clone(), 77.0);
    let codec = s.codec.as_ref().expect("still packed");
    assert!(codec.bits[0] > bits[0] && codec.bits[1..] == bits[1..]);
    assert_eq!(s.run_lengths(), runs, "the runs as they were");
    let check = |s: &CellStore, model: &Model| {
        assert_eq!(s.numeric_len(), model.len());
        for (k, v) in model {
            assert_eq!(s.get_number(k), *v, "{k:?}");
        }
        let mut seen = 0;
        s.for_each_number(|k, v| {
            assert_eq!(model.get(k), Some(&v), "{k:?}");
            seen += 1;
        });
        assert_eq!(seen, model.len());
        let region = vec![Some((0..30).collect::<Vec<ElementId>>()), None, Some(vec![1, 2, 3, 11])];
        let mut got: Vec<(Vec<ElementId>, f64)> = Vec::new();
        s.for_each_number_in(&region, |k, v| got.push((k.to_vec(), v)));
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let mut want: Vec<(Vec<ElementId>, f64)> = model
            .iter()
            .filter(|(k, _)| k[0] < 30 && [1, 2, 3, 11].contains(&k[2]))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        want.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, want);
        assert_eq!((s.get_text(&[1, 2, 3]), s.get_text(&[60, 61, 11]), s.get_text(&[2, 2, 2])), ("one", "two", ""));
    };
    check(&s, &model);
    // Writes, removals and merges go on over the new keys.
    for _ in 0..2000 {
        let k = vec![rnd(200), rnd(70), rnd(12)];
        let v = if rnd(5) == 0 { 0.0 } else { f64::from(rnd(1000)) + 0.25 };
        s.set_number(&k, v);
        if v == 0.0 {
            model.remove(&k);
        } else {
            model.insert(k, v);
        }
    }
    check(&s, &model);
    s.freeze();
    while let Some(job) = s.merge_job(true) {
        let run = job.run();
        s.complete_merge(job, run);
    }
    check(&s, &model);
}

/// Many numbers written at once (sorted into a run) leave the store as
/// writing them one by one does: over runs and a buffer, with removals,
/// cells written twice (the last wins), an id past the keys' bits; and
/// each cell's value before is given.
#[test]
fn numbers_written_as_a_run_are_those_written_one_by_one() {
    let seed = std::cell::Cell::new(5u64);
    let rnd = |m: u64| {
        let mut x = seed.get();
        x = crate::xorshift(x);
        seed.set(x);
        (x % m) as ElementId
    };
    let (mut bulk, mut one) = (CellStore::new(3, &[50, 50, 8]), CellStore::new(3, &[50, 50, 8]));
    // The same history in both: two runs and a buffer.
    for round in 0..3 {
        for _ in 0..4000 {
            let k = [rnd(60), rnd(60), rnd(10)];
            let v = if rnd(5) == 0 { 0.0 } else { f64::from(rnd(100)) + 0.5 };
            bulk.set_number(&k, v);
            one.set_number(&k, v);
        }
        if round < 2 {
            bulk.freeze();
            one.freeze();
        }
    }
    for (n, big) in [(9000usize, false), (70_000, true)] {
        let cells: Vec<(Vec<ElementId>, f64)> = (0..n)
            .map(|_| {
                (
                    vec![rnd(if big { 900 } else { 60 }), rnd(60), rnd(10)],
                    if rnd(6) == 0 { 0.0 } else { f64::from(rnd(1000)) - 300.0 },
                )
            })
            .collect();
        let pairs: Vec<(&[ElementId], f64)> = cells.iter().map(|(k, v)| (k.as_slice(), *v)).collect();
        let before: Vec<f64> = pairs.iter().map(|(k, _)| bulk.get_number(k)).collect();
        let olds = bulk.set_numbers_as_run(&pairs).expect("packed keys");
        assert_eq!(olds, before, "the values before");
        for (k, v) in &pairs {
            one.set_number(k, *v);
        }
        assert_eq!(bulk.numeric_len(), one.numeric_len());
        let (mut a, mut b) = (Vec::new(), Vec::new());
        bulk.for_each_number(|k, v| a.push((k.to_vec(), v)));
        one.for_each_number(|k, v| b.push((k.to_vec(), v)));
        a.sort_by(|x, y| x.0.cmp(&y.0));
        b.sort_by(|x, y| x.0.cmp(&y.0));
        assert_eq!(a, b);
        for (k, _) in &pairs {
            assert_eq!(bulk.get_number(k), one.get_number(k), "{k:?}");
        }
    }
    // Into an empty store.
    let mut empty = CellStore::new(2, &[10, 10]);
    let olds = empty.set_numbers_as_run(&[(&[1, 2][..], 3.0), (&[1, 2][..], 4.0), (&[0, 0][..], 0.0)]).unwrap();
    assert_eq!(olds, vec![0.0, 0.0, 0.0]);
    assert_eq!((empty.numeric_len(), empty.get_number(&[1, 2]), empty.run_lengths()), (1, 4.0, vec![1]));
}

/// A store whose dimension has used three quarters of its field is
/// given a wider one by a job that runs beside its reads and writes:
/// the cells written, removed and sorted into runs while the job ran
/// are there afterwards, and the ids the dimension grows into fit
/// without the runs being written again. A field widened where a write
/// overflows it calls the job off.
#[test]
fn widening_ahead_of_need_keeps_cells() {
    type Model = std::collections::HashMap<Vec<ElementId>, f64>;
    let seed = std::cell::Cell::new(21u64);
    let rnd = |m: u64| {
        let mut x = seed.get();
        x = crate::xorshift(x);
        seed.set(x);
        (x % m) as ElementId
    };
    let fill = |s: &mut CellStore, model: &mut Model, rounds: usize, ids: u64| {
        for round in 0..rounds {
            for _ in 0..3000 {
                let k = vec![rnd(ids), rnd(40), rnd(8)];
                let v = if round > 0 && rnd(4) == 0 { 0.0 } else { f64::from(rnd(1000)) + 0.5 };
                s.set_number(&k, v);
                if v == 0.0 {
                    model.remove(&k);
                } else {
                    model.insert(k, v);
                }
            }
            s.freeze();
        }
    };
    let check = |s: &CellStore, model: &Model| {
        assert_eq!(s.numeric_len(), model.len());
        for (k, v) in model {
            assert_eq!(s.get_number(k), *v, "{k:?}");
        }
        let mut seen = 0;
        s.for_each_number(|k, v| {
            assert_eq!(model.get(k), Some(&v), "{k:?}");
            seen += 1;
        });
        assert_eq!(seen, model.len());
        assert_eq!((s.get_text(&[1, 2, 3]), s.get_text(&[2, 2, 2])), ("one", ""));
    };
    let mut s = CellStore::new(3, &[40, 40, 8]);
    let mut model = Model::new();
    fill(&mut s, &mut model, 3, 40);
    s.set_text(&[1, 2, 3], "one");
    let bits = s.codec.as_ref().unwrap().bits.clone();
    let room = 1usize << bits[0];
    // Room in every field: nothing to do. Three quarters of the first
    // used: due, but not for a store smaller than asked.
    assert!(s.widen_job(&[room / 2, 40, 8], 0).is_none());
    let caps = [room * 3 / 4 + 1, 40, 8];
    assert!(s.widen_job(&caps, model.len() + 1).is_none());
    let job = s.widen_job(&caps, 0).expect("due");
    assert!(s.widen_job(&caps, 0).is_none(), "one job at a time");
    // While the job is out: writes and removals, a run more, a merge.
    fill(&mut s, &mut model, 1, room as u64);
    if let Some(merge) = s.merge_job(false) {
        let run = merge.run();
        s.complete_merge(merge, run);
    }
    for _ in 0..500 {
        let k = vec![rnd(room as u64), rnd(40), rnd(8)];
        s.set_number(&k, 3.25);
        model.insert(k, 3.25);
    }
    let built = job.run();
    assert!(built.is_some());
    assert!(s.complete_widen(job, built));
    let wider = s.codec.as_ref().unwrap().bits.clone();
    assert!(wider[0] > bits[0] && wider[1..] == bits[1..], "{bits:?} to {wider:?}");
    assert!(1usize << wider[0] >= caps[0] * 2);
    check(&s, &model);
    // The ids the dimension grows into fit as the keys are.
    let runs = s.run_lengths();
    let big = vec![room as ElementId + 5, 3, 2];
    s.set_number(&big, 77.0);
    model.insert(big, 77.0);
    assert_eq!(s.codec.as_ref().unwrap().bits, wider);
    assert_eq!(s.run_lengths(), runs);
    fill(&mut s, &mut model, 1, caps[0] as u64 * 2);
    while let Some(merge) = s.merge_job(true) {
        let run = merge.run();
        s.complete_merge(merge, run);
    }
    check(&s, &model);
    assert_eq!(s.codec.as_ref().unwrap().bits, wider);

    // A write that overflows a field while a job is out widens it where
    // it stands; the job's work is dropped.
    let mut s = CellStore::new(3, &[40, 40, 8]);
    let mut model = Model::new();
    fill(&mut s, &mut model, 2, 40);
    s.set_text(&[1, 2, 3], "one");
    let job = s.widen_job(&caps, 0).expect("due");
    let over = vec![room as ElementId * 9, 1, 1];
    s.set_number(&over, 5.0);
    model.insert(over, 5.0);
    let now = s.codec.as_ref().unwrap().bits.clone();
    assert!(now[0] > bits[0]);
    let built = job.run();
    assert!(!s.complete_widen(job, built));
    assert_eq!(s.codec.as_ref().unwrap().bits, now);
    check(&s, &model);
    assert!(s.widen_job(&[room * 2, 40, 8], 0).is_none(), "the field has room again");
}

/// What it costs a store of five million cells in three runs when a
/// dimension outgrows its bits
/// (`cargo test --release -p saltydb-core --lib widening_cost -- --ignored --nocapture`).
#[test]
#[ignore = "measurement"]
fn widening_cost() {
    let mut s = CellStore::new(3, &[4096, 4096, 64]);
    let mut seed = 5u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        (seed % m) as ElementId
    };
    for round in 0..3 {
        for _ in 0..1_700_000 {
            s.set_number(&[rnd(8000), rnd(8000), rnd(100)], f64::from(rnd(100_000)) + 0.5);
        }
        s.freeze();
        if round == 0 {
            while let Some(job) = s.merge_job(true) {
                let run = job.run();
                s.complete_merge(job, run);
            }
        }
    }
    let cells = s.numeric_len();
    let bits = s.codec.as_ref().unwrap().bits.clone();
    // Ahead of need, on a copy: the job's work beside the store, and
    // what is left to do under the store's lock (with 30,000 cells
    // written while the job ran).
    let mut ahead = s.clone();
    let caps = [(1usize << bits[0]) * 3 / 4 + 1, 4096, 64];
    let job = ahead.widen_job(&caps, 0).expect("due");
    let t = std::time::Instant::now();
    let built = job.run();
    let beside = t.elapsed();
    for _ in 0..30_000 {
        ahead.set_number(&[rnd(8000), rnd(8000), rnd(100)], 1.5);
    }
    let t = std::time::Instant::now();
    assert!(ahead.complete_widen(job, built));
    println!("{cells} cells widened ahead of need: {beside:?} beside the store, {:?} under its lock", t.elapsed());
    let t = std::time::Instant::now();
    s.set_number(&[1 << bits[0], 1, 1], 1.0);
    println!("{cells} cells in runs of {:?}: a field widened in {:?}", s.run_lengths(), t.elapsed());
}

/// A transaction's cells read back as they were written: numbers over
/// numbers, strings over numbers and back, cells cleared, across more
/// than one block of keys, by key, in turn and taken out.
#[test]
fn an_overlay_holds_the_cells_written() {
    let mut o = Overlay::default();
    let mut model: std::collections::HashMap<Vec<ElementId>, CellValue> = Default::default();
    let mut seed = 3u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        (seed % m) as ElementId
    };
    assert!(o.is_empty() && o.number(&[1, 2, 3]).is_none() && !o.contains_key(&[1, 2, 3]));
    for i in 0..(SLOTS * 2 + 500) {
        let k = vec![rnd(300), rnd(300), rnd(4)];
        let v = match rnd(20) {
            0 => CellValue::String(format!("s{i}")),
            1 => CellValue::Number(0.0),
            _ => CellValue::Number(i as f64 + 0.5),
        };
        match rnd(3) {
            0 => o.insert(k.clone().into(), v.clone()),
            1 => o.put(&k, &v),
            _ => {
                o.insert_if_absent(&k, v.clone());
                if model.contains_key(&k) {
                    continue;
                }
            }
        }
        model.insert(k, v);
    }
    let check = |o: &Overlay, model: &std::collections::HashMap<Vec<ElementId>, CellValue>| {
        assert_eq!(o.len(), model.len());
        for (k, v) in model {
            assert!(o.contains_key(k));
            match v {
                CellValue::Number(n) => assert_eq!((o.number(k), o.text(k)), (Some(*n), Some("")), "{k:?}"),
                CellValue::String(s) => {
                    assert_eq!((o.number(k), o.text(k)), (Some(0.0), Some(s.as_str())), "{k:?}")
                }
            }
        }
        assert_eq!(o.number(&[900, 1, 1]), None);
        let mut seen = 0;
        for (k, n) in o.numbers() {
            assert_eq!(model.get(k), Some(&CellValue::Number(n)), "{k:?}");
            seen += 1;
        }
        for (k, s) in o.texts() {
            assert_eq!(model.get(k), Some(&CellValue::String(s.to_string())), "{k:?}");
            seen += 1;
        }
        assert_eq!(seen, model.len());
    };
    check(&o, &model);
    assert!(o.numbers.slots > SLOTS * 2 / 2 && !o.numbers.gone.is_empty());
    let copy = o.clone();
    o.clear_where(|k| k[2] == 1);
    for (k, v) in model.iter_mut() {
        if k[2] == 1 {
            *v = match v {
                CellValue::Number(_) => CellValue::Number(0.0),
                CellValue::String(_) => CellValue::String(String::new()),
            };
        }
    }
    check(&o, &model);
    assert!(copy.numbers().any(|(k, n)| k[2] == 1 && n != 0.0), "a copy keeps its cells");
    let taken: std::collections::HashMap<Vec<ElementId>, CellValue> =
        o.into_cells().map(|(k, v)| (k.to_vec(), v)).collect();
    assert_eq!(taken, model);
}

/// A cursor over a run answers as a search of its keys does, whatever
/// the gaps between the keys asked for: none, a few keys, many blocks,
/// before the first key and past the last.
#[test]
fn run_cursor_finds_what_a_search_finds() {
    let mut seed = 11u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        seed % m
    };
    for (count, spread, step) in [
        (1usize, 10u64, 3u64),
        (127, 50, 5),
        (128, 50, 400),
        (129, 3, 2),
        (5000, 40, 7),
        (5000, 40, 3000),
        (20_000, 1000, 90_000),
    ] {
        let mut keys: Vec<u128> = Vec::with_capacity(count);
        let mut k = 1000u128;
        for _ in 0..count {
            k += 1 + rnd(spread) as u128;
            keys.push(k);
        }
        let packed = PackedKeys::from_sorted(keys.iter().copied());
        let mut cursor = RunCursor::new();
        let (mut ask, mut found) = (990u128, 0usize);
        while ask < k + 2 * step as u128 {
            let want = keys.binary_search(&ask).is_ok();
            assert_eq!(cursor.holds(&packed, ask), want, "{count} keys, step {step}, key {ask}");
            // Asked twice: the same answer.
            assert_eq!(cursor.holds(&packed, ask), want);
            found += usize::from(want);
            ask += 1 + rnd(step) as u128;
        }
        // (Where the keys asked for are dense, some are found.)
        assert!(found > 0 || count < 200 || step > spread, "{count} keys, step {step}");
    }
}

/// A copy of a store (a reader's snapshot) shares the write buffer and
/// the string cells with it, and keeps what it saw when the store is
/// written afterwards, removals and wide keys included.
#[test]
fn a_copy_keeps_its_cells() {
    for arity in [3usize, 40] {
        let key = |i: u32| -> Vec<ElementId> { (0..arity as u32).map(|p| (i + p) % 50).collect() };
        let mut s = CellStore::new(arity, &vec![50; arity]);
        for i in 0..40 {
            s.set_number(&key(i), i as f64 + 1.0);
            s.set_text(&key(i + 100), &format!("t{i}"));
        }
        let copy = s.clone();
        for i in 0..40 {
            s.set_number(&key(i), if i % 2 == 0 { 0.0 } else { -1.0 });
            s.set_text(&key(i + 100), if i % 2 == 0 { "" } else { "new" });
        }
        s.set_number(&key(45), 7.0);
        for i in 0..40 {
            assert_eq!(copy.get_number(&key(i)), i as f64 + 1.0);
            assert_eq!(copy.get_text(&key(i + 100)), format!("t{i}"));
            assert_eq!(s.get_number(&key(i)), if i % 2 == 0 { 0.0 } else { -1.0 });
            assert_eq!(s.get_text(&key(i + 100)), if i % 2 == 0 { "" } else { "new" });
        }
        assert_eq!((copy.get_number(&key(45)), s.get_number(&key(45))), (0.0, 7.0));
        assert_eq!((copy.numeric_len(), s.numeric_len()), (40, 21));
    }
}

/// A store re-keyed under an element order holds the same cells, and
/// everything a store does works over the new keys.
#[test]
fn relayout_keeps_cells() {
    type Model = std::collections::HashMap<Vec<ElementId>, f64>;
    fn check(s: &CellStore, model: &Model) {
        assert_eq!(s.numeric_len(), model.len());
        for (k, v) in model {
            assert_eq!(s.get_number(k), *v, "{k:?}");
        }
        let mut seen = 0;
        s.for_each_number(|k, v| {
            assert_eq!(model.get(k), Some(&v), "{k:?}");
            seen += 1;
        });
        assert_eq!(seen, model.len());
        let region: Vec<Option<Vec<ElementId>>> = vec![Some(vec![0, 1, 2, 3, 50, 199]), None, Some(vec![2, 5, 6, 19])];
        let inside = |k: &[ElementId]| k.iter().zip(&region).all(|(e, r)| r.as_ref().is_none_or(|ids| ids.contains(e)));
        let mut want: Vec<(Vec<ElementId>, f64)> =
            model.iter().filter(|(k, _)| inside(k)).map(|(k, v)| (k.clone(), *v)).collect();
        want.sort_by(|a, b| a.0.cmp(&b.0));
        let mut got: Vec<(Vec<ElementId>, f64)> = Vec::new();
        s.for_each_number_in(&region, |k, v| got.push((k.to_vec(), v)));
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, want);
        let mut parts: Vec<(Vec<ElementId>, f64)> = Vec::new();
        for t in s.scan_tasks(5, &region) {
            s.scan_task(t, &region, &mut |k, v| parts.push((k.to_vec(), v)));
        }
        parts.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(parts, want);
    }
    fn one_run(s: &mut CellStore) {
        s.freeze();
        while let Some(job) = s.merge_all_job() {
            let run = job.run();
            s.complete_merge(job, run);
        }
        assert_eq!(s.runs.len(), 1);
    }
    let mut s = CellStore::new(3, &[200, 50, 20]);
    let mut model = Model::new();
    let mut seed = 11u64;
    let mut rnd = |m: u64| {
        seed = crate::xorshift(seed);
        (seed % m) as ElementId
    };
    for _ in 0..60_000 {
        let k = vec![rnd(200), rnd(50), rnd(20)];
        let v = (rnd(1000) + 1) as f64 / 8.0;
        s.set_number(&k, v);
        model.insert(k, v);
    }
    s.set_text(&[7, 8, 9], "seven");
    one_run(&mut s);
    // The first position backwards, the second as it is, the third shuffled.
    let tables = vec![(0..200).rev().collect(), Vec::new(), (0..20).map(|i| i * 7 % 20).collect()];
    let job = s.relayout_job(tables.clone()).unwrap();
    assert!(s.relayout_pending());
    assert!(s.relayout_job(tables.clone()).is_none(), "one job at a time");
    // Writes while the job is out stay in the buffer and are re-keyed.
    for i in 0..500 {
        let k = vec![rnd(200), rnd(50), rnd(20)];
        let v = if i % 4 == 0 { 0.0 } else { i as f64 + 0.5 };
        s.set_number(&k, v);
        if v == 0.0 {
            model.remove(&k);
        } else {
            model.insert(k, v);
        }
    }
    let built = job.run();
    assert!(s.complete_relayout(job, built));
    assert!(!s.relayout_pending());
    let held: Vec<Vec<ElementId>> = s.layout().unwrap().tables().iter().map(|t| t.to_vec()).collect();
    assert_eq!(held, tables);
    check(&s, &model);
    assert_eq!(s.get_text(&[7, 8, 9]), "seven");
    // The keys sort by ordinal: element 199 of the first position is first.
    let codec = s.codec.clone().unwrap();
    assert_eq!(codec.ord_at(codec.encode(&[199, 0, 7]), 0), 0);
    assert_eq!(codec.ord_at(codec.encode(&[199, 0, 7]), 2), 1);
    // Merges keep the order.
    one_run(&mut s);
    check(&s, &model);
    // An id beyond the tables grows the key and keeps the order.
    s.set_number(&[5000, 60, 25], 4.0);
    model.insert(vec![5000, 60, 25], 4.0);
    assert!(s.layout().is_some());
    check(&s, &model);
    one_run(&mut s);
    check(&s, &model);
    // Frames go into a store told the order as they are, and are
    // refused by one that was not.
    let bits = s.codec.as_ref().unwrap().bits.clone();
    let caps: Vec<usize> = bits.iter().map(|&b| 1usize << (b - 1)).collect();
    let mut l = CellStore::loader(3, &caps);
    l.set_layout(s.layout().unwrap().clone());
    s.run_frames(|f| l.push_run_frame(f)).unwrap();
    s.for_each_layer_number(|k, v| if v == 0.0 { l.push_removal(k) } else { l.push_number(k, v) });
    let t = l.finish();
    assert_eq!(t.layout(), s.layout());
    assert_eq!(t.run_lengths(), s.run_lengths());
    check(&t, &model);
    let mut l = CellStore::loader(3, &caps);
    assert!(s.run_frames(|f| l.push_run_frame(f)).is_err());
    // A store that already holds cells under other keys decodes them.
    let mut l = CellStore::loader(3, &[1 << 20, 64, 32]);
    l.push_text(&[1, 1, 1], "one");
    l.set_layout(s.layout().unwrap().clone());
    s.run_frames(|f| l.push_run_frame(f)).unwrap();
    let t = l.finish();
    assert!(t.layout().is_none());
    check(&t, &model);
    // Elements go as before.
    assert!(s.purge(0, &[1, 2, 3]) > 0);
    model.retain(|k, _| ![1, 2, 3].contains(&k[0]));
    assert_eq!(s.text_len(), 1);
    assert!(s.purge(2, &[9]) > 0);
    model.retain(|k, _| k[2] != 9);
    assert_eq!(s.text_len(), 0);
    check(&s, &model);
    // A job gives way to a run made meanwhile; the store stays as it is.
    one_run(&mut s);
    let before = s.layout().cloned();
    let job = s.relayout_job(vec![Vec::new(); 3]).unwrap();
    s.set_number(&[4, 4, 4], 1.25);
    model.insert(vec![4, 4, 4], 1.25);
    s.freeze();
    assert!(!s.relayout_pending());
    let built = job.run();
    assert!(built.is_none());
    assert!(!s.complete_relayout(job, built));
    assert_eq!(s.layout().cloned(), before);
    check(&s, &model);
    // Back to element ids.
    one_run(&mut s);
    let job = s.relayout_job(vec![Vec::new(); 3]).unwrap();
    let built = job.run();
    assert!(s.complete_relayout(job, built));
    let codec = s.codec.clone().unwrap();
    assert_eq!(codec.ord_at(codec.encode(&[199, 0, 7]), 0), 199);
    check(&s, &model);
    // Several runs (an idle merge leaves a large oldest run apart from a
    // few newer ones): newer values and removals win.
    let mut changed = Vec::new();
    for i in 0..300 {
        let k = vec![rnd(200), rnd(50), rnd(20)];
        let v = if i % 3 == 0 { 0.0 } else { i as f64 + 0.25 };
        s.set_number(&k, v);
        changed.push((k, v));
        if i % 100 == 99 {
            s.freeze();
        }
    }
    for (k, v) in changed {
        if v == 0.0 {
            model.remove(&k);
        } else {
            model.insert(k, v);
        }
    }
    assert!(s.runs.len() > 1);
    let job = s.relayout_job(tables.clone()).expect("a job over several runs");
    let built = job.run();
    assert!(s.complete_relayout(job, built));
    assert_eq!(s.runs.len(), 1);
    let held: Vec<Vec<ElementId>> = s.layout().unwrap().tables().iter().map(|t| t.to_vec()).collect();
    assert_eq!(held, tables);
    check(&s, &model);
}

#[test]
fn purge_by_dimension() {
    let mut s = CellStore::new(2, &[8, 8]);
    s.set_number(&[1, 1], 1.0);
    s.set_number(&[2, 1], 1.0);
    s.set_text(&[2, 3], "a");
    assert_eq!(s.purge(0, &[2]), 2);
    assert_eq!(s.numeric_len(), 1);
    assert_eq!(s.text_len(), 0);
}

/// A string written after a copy of the store was taken (a snapshot, a
/// checkpoint) copies the part of the strings it is in, not all of them;
/// the copy keeps what it held. Packed keys and wide ones.
#[test]
fn a_string_written_after_a_copy_shares_the_others() {
    for caps in [vec![2000usize, 100, 4], vec![usize::MAX >> 1; 5]] {
        let arity = caps.len();
        let mut s = CellStore::new(arity, &caps);
        assert_eq!(s.codec.is_some(), arity == 3);
        let key = |i: u32| -> Vec<ElementId> {
            let mut k = vec![0; arity];
            (k[0], k[1]) = (i % 2000, i / 2000);
            k
        };
        for i in 0..20_000 {
            s.set_text(&key(i), &format!("comment {i}"));
        }
        let copy = s.clone();
        assert!(std::sync::Arc::ptr_eq(&s.text, &copy.text), "a copy shares the strings");
        s.set_text(&key(7), "changed");
        s.set_text(&key(8), "");
        assert_eq!((s.get_text(&key(7)), copy.get_text(&key(7))), ("changed", "comment 7"));
        assert_eq!((s.get_text(&key(8)), copy.get_text(&key(8))), ("", "comment 8"));
        assert_eq!((s.text_len(), copy.text_len()), (19_999, 20_000));
        // The other cells' texts are the ones the copy holds.
        let shared = (0..20_000).filter(|i| s.get_text(&key(*i)).as_ptr() == copy.get_text(&key(*i)).as_ptr()).count();
        assert!(shared >= 19_998, "{shared}");
        // Elements taken away take their strings with them.
        let mut purged = copy.clone();
        assert_eq!(purged.purge(0, &[7, 8]), 20);
        assert_eq!((purged.text_len(), purged.get_text(&key(7)), purged.get_text(&key(9))), (19_980, "", "comment 9"));
        assert_eq!(copy.text_len(), 20_000);
        let mut n = 0;
        purged.for_each_text(|k, v| {
            assert_eq!(v, format!("comment {}", k[0] + k[1] * 2000));
            n += 1;
        });
        assert_eq!(n, 19_980);
    }
    // Wider keys keep the strings, and a value written again is one text.
    let mut s = CellStore::new(2, &[16, 16]);
    for i in 0..16 {
        s.set_text(&[i, 3], if i % 2 == 0 { "open" } else { "closed" });
    }
    assert_eq!(s.get_text(&[0, 3]).as_ptr(), s.get_text(&[14, 3]).as_ptr());
    s.set_text(&[70_000, 3], "far");
    assert_eq!((s.get_text(&[5, 3]), s.get_text(&[70_000, 3]), s.text_len()), ("closed", "far", 17));
}

/// A view held of a transaction's cells shares them; a write made while
/// it is held leaves the view as it was.
#[test]
fn a_view_of_an_overlay_shares_it() {
    let base = CellStore::new(2, &[100, 100]);
    let mut o = std::sync::Arc::new(Overlay::default());
    for i in 0..1000u32 {
        std::sync::Arc::make_mut(&mut o).put(&[i % 100, i / 100], &CellValue::Number(f64::from(i)));
    }
    let held = StoreView::overlaid(&base, &o).detach();
    assert!(std::sync::Arc::ptr_eq(&o, held.overlay.as_ref().unwrap()));
    std::sync::Arc::make_mut(&mut o).put(&[5, 0], &CellValue::Number(-1.0));
    assert_eq!((held.view().get_number(&[5, 0]), o.number(&[5, 0])), (5.0, Some(-1.0)));
    drop(held);
    // With no view held, a write is made where the cells are.
    let at = std::sync::Arc::as_ptr(&o);
    std::sync::Arc::make_mut(&mut o).put(&[6, 0], &CellValue::Number(-2.0));
    assert_eq!(at, std::sync::Arc::as_ptr(&o));
}

/// Layouts that number a position the same way share its tables (the order
/// of a dimension's elements is the same in every cube that has it), and
/// tell the same layout id as tables of their own would.
#[test]
fn layouts_share_the_tables_of_a_position() {
    let order: Vec<ElementId> = (0..5000u32).rev().collect();
    let other: Vec<ElementId> = (0..7u32).collect();
    let a = Layout::from_tables(vec![order.clone(), other.clone()]).unwrap();
    let b = Layout::from_tables(vec![other.clone(), order.clone(), vec![]]).unwrap();
    assert!(std::sync::Arc::ptr_eq(&a.tables()[0], &b.tables()[1]));
    assert!(std::sync::Arc::ptr_eq(&a.tables()[1], &b.tables()[0]));
    assert_ne!(a, b);
    assert_eq!((a.ord_of(0, 4999), a.ord_of(0, 0), b.ord_of(1, 4999)), (0, 4999, 0));
    // (The same tables, the same id: run files name their layout by it.)
    let again = Layout::from_tables(vec![order.clone(), other]).unwrap();
    assert_eq!(a, again);
    // Not a permutation: no layout.
    assert!(Layout::from_tables(vec![vec![0, 0]]).is_none());
    assert!(Layout::from_tables(vec![vec![0, 2]]).is_none());
    // Tables no layout holds are made anew.
    drop((a, b, again));
    let later = Layout::from_tables(vec![order]).unwrap();
    assert_eq!(later.tables()[0].len(), 5000);
}

/// A store's footprint names every part a cell takes bytes in, the key
/// filter among them, and sorts the value blocks by how they are packed.
#[test]
fn the_footprint_counts_every_part_of_a_store() {
    let caps = [1024usize, 1024];
    let cell = |i: usize| [(i % 1024) as ElementId, (i / 1024) as ElementId];
    let mut l = CellStore::loader(2, &caps);
    // Block 0: one value (0 bits); 1: amounts of 1 to 100 (7 bits);
    // 2: square roots (plain f64s).
    for i in 0..128 {
        l.push_number(&cell(i), 42.0);
    }
    for i in 128..256 {
        l.push_number(&cell(i), (i % 100 + 1) as f64);
    }
    for i in 256..384 {
        l.push_number(&cell(i), (i as f64).sqrt());
    }
    let mut store = l.finish();
    store.set_number(&cell(5000), 3.0);
    let f = store.footprint();
    assert_eq!(f.value_widths, [1, 1, 0, 0, 0, 1], "{f:?}");
    assert_eq!(f.value_raw, 128 * 8);
    assert_eq!(f.value_blocks, 3 * 24);
    assert_eq!(f.key_widths.iter().sum::<usize>(), 3);
    assert!(f.key_filter > 0 && f.zones > 0 && f.keys > 0 && f.buffer > 0, "{f:?}");
    // (One run, the oldest: no Bloom filter of its own.)
    assert_eq!(f.bloom, 0);
    assert_eq!(f.total(), store.numeric_bytes());
}

/// The oldest run of a store with narrow keys holds no Bloom filter: the
/// store's key filter answers for it, in the store and in every copy of it
/// (they share the filter's bits). Newer runs keep theirs. A copy written
/// to takes the bits for its own, so its keys never reach the store's.
#[test]
fn the_oldest_run_needs_no_bloom_filter_of_its_own() {
    let cell = |i: u32| [i % 1000, i / 1000];
    let mut s = CellStore::new(2, &[1024, 1024]);
    for i in 0..50_000u32 {
        s.set_number(&cell(i), f64::from(i) + 1.0);
    }
    s.freeze();
    assert_eq!(s.runs.len(), 1);
    assert!(s.runs[0].bloom.is_empty(), "the first run is the oldest");
    for i in 50_000..60_000u32 {
        s.set_number(&cell(i), f64::from(i) + 1.0);
    }
    s.freeze();
    assert!(!s.runs[1].bloom.is_empty(), "a newer run keeps its filter");
    while let Some(job) = s.merge_job(true) {
        let run = job.run();
        s.complete_merge(job, run);
    }
    assert_eq!(s.runs.len(), 1);
    assert!(s.runs[0].bloom.is_empty(), "a merge of the oldest run makes the oldest run");
    assert_eq!(s.footprint().bloom, 0);
    s.set_number(&cell(70_000), 3.0);
    s.freeze();
    // A reader's copy: the store's bits, and every cell read as stored.
    let copy = s.clone();
    assert!(std::sync::Arc::ptr_eq(&copy.filter.bits, &s.filter.bits));
    let mut cur = ReadCursor::default();
    for i in (0..60_000u32).step_by(7) {
        assert_eq!(copy.get_number(&cell(i)), f64::from(i) + 1.0, "cell {i}");
        assert_eq!(copy.get_number_near(&mut cur, &cell(i)), f64::from(i) + 1.0, "cell {i}");
    }
    assert_eq!(copy.get_number(&cell(70_000)), 3.0);
    assert_eq!(copy.get_number(&cell(80_000)), 0.0);
    // A copy written to: bits of its own; the store's never see its keys.
    let mut written = s.clone();
    let before = s.filter.bits.to_vec();
    let fresh = (90_000..99_000u32).find(|&i| !s.filter.may_contain(key_hash(s.key(&cell(i)).unwrap()))).unwrap();
    written.set_number(&cell(fresh), 5.0);
    assert!(!std::sync::Arc::ptr_eq(&written.filter.bits, &s.filter.bits));
    assert_eq!(s.filter.bits.to_vec(), before);
    assert_eq!(written.get_number(&cell(fresh)), 5.0);
    assert_eq!(s.get_number(&cell(fresh)), 0.0);
    // The store keeps setting the bits its copies read.
    s.set_number(&cell(95_000), 6.0);
    assert!(copy.filter.bits.may_contain(key_hash(s.key(&cell(95_000)).unwrap())));
}

/// Keys packed with wider fields, in passing or by a job ahead of need:
/// the oldest run is written again without a Bloom filter, and the key
/// filter over the new keys is there at once (no read waits for a write to
/// rebuild it), covering the runs, the recent writes and every key since.
#[test]
fn widened_keys_keep_the_oldest_run_without_a_bloom_filter() {
    let cell = |i: u32| [i % 1000, i / 1000];
    let check = |s: &CellStore, upto: u32| {
        assert!(s.runs[0].bloom.is_empty(), "the oldest run");
        assert!(s.runs[1..].iter().all(|r| !r.bloom.is_empty()), "newer runs");
        assert!(!s.filter.bits.is_empty(), "the key filter, at once");
        for i in (0..upto).step_by(13) {
            let c = cell(i);
            assert!(s.filter.may_contain(key_hash(s.key(&c).unwrap())), "cell {i} in the filter");
            assert_eq!(s.get_number(&cell(i)), f64::from(i) + 1.0, "cell {i}");
        }
    };
    let fill = |s: &mut CellStore, from: u32, to: u32| {
        for i in from..to {
            s.set_number(&cell(i), f64::from(i) + 1.0);
        }
    };
    // In passing: a write past the fields' room.
    let mut s = CellStore::new(2, &[1024, 64]);
    fill(&mut s, 0, 40_000);
    s.freeze();
    fill(&mut s, 40_000, 50_000);
    s.freeze();
    fill(&mut s, 50_000, 51_000);
    let bits = s.codec.as_ref().unwrap().bits.clone();
    s.set_number(&[7, 5000], 9.0);
    assert_ne!(s.codec.as_ref().unwrap().bits, bits, "widened");
    check(&s, 51_000);
    assert_eq!(s.get_number(&[7, 5000]), 9.0);
    // By a job, with a run made and cells written while it ran.
    let mut s = CellStore::new(2, &[1024, 64]);
    fill(&mut s, 0, 40_000);
    s.freeze();
    let job = s.widen_job(&[1024, 100], 0).expect("a field three quarters used");
    fill(&mut s, 40_000, 50_000);
    s.freeze();
    fill(&mut s, 50_000, 51_000);
    let built = job.run();
    assert!(s.complete_widen(job, built));
    check(&s, 51_000);
}

/// A relayout writes every key again, so the fields of the positions it
/// orders take the bits their elements need with a third more room, not the
/// room the keys were first given; a key written meanwhile for an element
/// beyond those fields drops the job and leaves the store as it was.
#[test]
fn a_relayout_packs_the_keys_tight() {
    let cell = |i: u32| [i % 3000, i / 3000];
    let fill = |s: &mut CellStore| {
        for i in 0..60_000u32 {
            s.set_number(&cell(i), f64::from(i) + 1.0);
        }
        s.freeze();
    };
    // 3000 and 20 ids, given room for twice as many: 13 and 6 bits.
    let reversed = |n: u32| (0..n).rev().collect::<Vec<ElementId>>();
    let mut s = CellStore::new(2, &[3000, 20]);
    assert_eq!(s.codec.as_ref().unwrap().bits, vec![13, 6]);
    fill(&mut s);
    let job = s.relayout_job(vec![reversed(3000), Vec::new()]).unwrap();
    let built = job.run();
    assert!(s.complete_relayout(job, built));
    // 3000 ids with a third more room: 12 bits; the position with no
    // order keeps its field.
    assert_eq!(s.codec.as_ref().unwrap().bits, vec![12, 6]);
    for i in (0..60_000u32).step_by(7) {
        assert_eq!(s.get_number(&cell(i)), f64::from(i) + 1.0, "cell {i}");
    }
    // An element made while the job ran that the tighter field cannot hold.
    let mut s = CellStore::new(2, &[3000, 20]);
    fill(&mut s);
    let job = s.relayout_job(vec![reversed(3000), Vec::new()]).unwrap();
    s.set_number(&[5000, 1], 7.0);
    let built = job.run();
    assert!(!s.complete_relayout(job, built));
    assert_eq!(s.codec.as_ref().unwrap().bits, vec![13, 6]);
    assert_eq!(s.get_number(&[5000, 1]), 7.0);
    assert_eq!(s.get_number(&cell(59_999)), 60_000.0);
}

/// Rates to five places and more (exchange rates, shares) are packed as
/// scaled integers to ten places, bit for bit, where a block of them was
/// held as plain f64s.
#[test]
fn rates_to_ten_places_are_packed() {
    // (As read from text: the nearest doubles to the decimals.)
    let rates: Vec<f64> = (0..128).map(|i| f64::from(108_000 + i) / 1e5).collect();
    let shares: Vec<f64> = (0..128).map(|i| f64::from(i * 7) / 1e10).collect();
    for values in [rates, shares] {
        let p = PackedValues::from_vec(values.clone());
        assert_ne!(p.blocks[0].width, RAW, "{:?}", &values[..3]);
        for (i, v) in values.iter().enumerate() {
            assert_eq!(p.get(i).to_bits(), v.to_bits(), "value {i}: {v}");
        }
        let mut out = [0f64; BLOCK];
        p.decode_block(0, &mut out);
        assert!(out.iter().zip(&values).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(p.bytes() < 128 * 8 / 2, "{} bytes", p.bytes());
    }
}

/// The bytes a cell would take under another order of the positions are
/// the bytes a store packed in that order takes (keys and values): with a
/// measure most significant, each block of values is one measure's, which
/// packs them closer; an estimate of a sample comes near the whole.
#[test]
fn order_estimates_are_what_a_store_in_that_order_takes() {
    // Positions: a measure of 3 (whole amounts, decimals, large numbers),
    // 3000 items, 12 months; the measure least significant.
    let caps = [3usize, 3000, 12];
    let mut cells: Vec<([ElementId; 3], f64)> = Vec::new();
    let mut seed = 7u64;
    for item in 0..3000u32 {
        for month in 0..12u32 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            if !(seed >> 33).is_multiple_of(3) {
                continue;
            }
            let r = (seed >> 40) as u32;
            cells.push(([0, item, month], f64::from(r % 100 + 1)));
            cells.push(([1, item, month], f64::from(r % 1_000_000) / 100.0));
            cells.push(([2, item, month], f64::from(r) * 1000.0 + 0.5));
        }
    }
    let store_in = |order: &[usize]| {
        // The store whose own order (position 0 least significant) is
        // `order`: its position j holds position order[j].
        let c: Vec<usize> = order.iter().map(|&p| caps[p]).collect();
        let mut l = CellStore::loader(3, &c);
        let mut moved: Vec<(Vec<ElementId>, f64)> =
            cells.iter().map(|(k, v)| (order.iter().map(|&p| k[p]).collect(), *v)).collect();
        moved.sort_by(|a, b| a.0.iter().rev().cmp(b.0.iter().rev()));
        for (k, v) in &moved {
            l.push_number(k, *v);
        }
        let s = l.finish();
        assert_eq!(s.run_lengths().len(), 1);
        let f = s.footprint();
        (
            (f.keys as f64) / cells.len() as f64,
            (f.value_blocks + f.value_words + f.value_raw) as f64 / cells.len() as f64,
        )
    };
    let mut s = CellStore::loader(3, &caps);
    let mut sorted = cells.clone();
    sorted.sort_by(|a, b| a.0.iter().rev().cmp(b.0.iter().rev()));
    for (k, v) in &sorted {
        s.push_number(k, *v);
    }
    let s = s.finish();
    let orders = vec![vec![0, 1, 2], vec![1, 2, 0], vec![2, 1, 0]];
    let all = s.order_estimates(&orders, usize::MAX).unwrap();
    for e in &all {
        let (keys, values) = store_in(&e.order);
        assert!((e.keys - keys).abs() <= keys * 0.02 + 0.01, "{e:?}: keys {keys}");
        assert!((e.values - values).abs() <= values * 0.02 + 0.01, "{e:?}: values {values}");
    }
    // The measure most significant packs the values closer.
    assert!(all[1].values < all[0].values * 0.8, "{all:?}");
    // A sample of a tenth: near the whole.
    let sample = s.order_estimates(&orders, cells.len() / 10).unwrap();
    for (a, b) in sample.iter().zip(&all) {
        assert!((a.bytes() - b.bytes()).abs() <= b.bytes() * 0.15, "{a:?} against {b:?}");
    }
    assert!(s.order_estimates(&[vec![0, 0, 1]], 100).is_none(), "not an order");
}

/// The room an array holds (a mapped array: its length).
fn room<T: crate::mapped::Plain>(b: &Buf<T>) -> usize {
    match b {
        Buf::Vec(v) => v.capacity(),
        _ => b.len(),
    }
}

/// A run built for a known number of keys grows its words to what the
/// blocks so far project, not by doubling: at no point does it hold much
/// more room than the finished run's words (memory audit 7).
#[test]
fn a_run_of_known_size_grows_its_words_by_projection() {
    let codec = KeyCodec::from_bits(&[20, 20, 20]);
    let n = 300_000usize;
    let mut seed = 7u64;
    let mut keys: Vec<u128> = (0..n)
        .map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            u128::from(seed >> 4) & ((1u128 << 60) - 1)
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut b = RunBuilder::with_capacity(codec, keys.len());
    let (mut most_keys, mut most_values, mut grown) = (0, 0, 0);
    for (i, k) in keys.iter().enumerate() {
        b.push(*k, (i % 1000) as f64 + 1.0);
        let r = room(&b.keys.words);
        grown += usize::from(r > most_keys);
        most_keys = most_keys.max(r);
        most_values = most_values.max(room(&b.values.words));
    }
    let run = b.finish();
    let RunKeys::Narrow(packed) = &run.keys else { unreachable!() };
    let (kw, vw) = (packed.words.len(), run.values.words.len());
    assert!(kw > 100_000, "{kw}");
    assert!(most_keys <= kw + kw / 8 + 2 * BLOCK, "key words: room {most_keys} for {kw}");
    assert!(most_values <= vw + vw / 8 + 2 * BLOCK, "value words: room {most_values} for {vw}");
    // Few times grown (each a copy of the words).
    assert!(grown < 40, "grown {grown} times");
    assert_eq!(room(&packed.words), kw);
    for (i, k) in keys.iter().enumerate().step_by(997) {
        assert_eq!(packed.get(i), *k);
        assert_eq!(run.values.get(i), (i % 1000) as f64 + 1.0);
    }
}

/// A run loaded from frames keeps what it holds, not the room its arrays
/// grew to as frame after frame was added.
#[test]
fn a_run_loaded_from_frames_keeps_no_room() {
    let n = 3 * (FRAME_BLOCKS * BLOCK) / 2;
    let caps = [4096usize, 4096];
    let cell = |i: usize| [(i % 4096) as ElementId, (i / 4096) as ElementId];
    let mut l = CellStore::loader(2, &caps);
    for i in 0..n {
        l.push_number(&cell(i), (i % 97 + 1) as f64);
    }
    let s = l.finish();
    let mut l = CellStore::loader(2, &caps);
    let mut frames = 0;
    s.run_frames(|f| {
        frames += 1;
        l.push_run_frame(f)
    })
    .unwrap();
    assert!(frames >= 2);
    let t = l.finish();
    assert_eq!(t.runs.len(), 1);
    let RunKeys::Narrow(k) = &t.runs[0].keys else { unreachable!() };
    assert_eq!(room(&k.words), k.words.len());
    assert_eq!(room(&k.fences), k.fences.len());
    assert_eq!(room(&t.runs[0].values.words), t.runs[0].values.words.len());
    assert_eq!(room(&t.runs[0].values.blocks), t.runs[0].values.blocks.len());
    for i in [0, 1, n / 2, n - 1] {
        assert_eq!(t.get_number(&cell(i)), (i % 97 + 1) as f64);
    }
}

/// A loader of a store whose keys are not packed (ids past 128 bits
/// together) holds the cells' ids one after another, not a boxed key a
/// cell (memory audit 27), and makes one run of them in key order, a later
/// cell of a key winning.
#[test]
fn a_wide_loader_holds_ids_flat_and_keeps_the_later_cell() {
    let caps = [1usize << 30; 5];
    let mut l = CellStore::loader(5, &caps);
    let key = |i: u32| [i % 7, 1 << 29, i, 3, i / 3];
    for i in (0..3000u32).rev() {
        l.push_number(&key(i), f64::from(i) + 0.5);
    }
    l.push_number(&key(17), 99.0);
    l.push_number(&key(2999), 98.0);
    assert_eq!((l.wide.len(), l.wide_values.len()), (3002 * 5, 3002));
    let s = l.finish();
    assert!(!s.is_narrow());
    assert_eq!(s.run_lengths(), vec![3000]);
    assert_eq!(s.numeric_len(), 3000);
    assert_eq!(s.get_number(&key(17)), 99.0);
    assert_eq!(s.get_number(&key(2999)), 98.0);
    assert_eq!(s.get_number(&key(5)), 5.5);
    let mut last: Option<Vec<ElementId>> = None;
    s.for_each_number(|k, _| {
        assert!(last.as_deref().is_none_or(|l| l < k), "in key order");
        last = Some(k.to_vec());
    });
}

/// A wide loader's run holds its cells' places in four bytes only where
/// they fit: places of a type too small are refused, never cut short (past
/// 2^32 cells, places in four bytes wrapped and the cells after were lost),
/// and places of any type make the same run.
#[test]
fn a_wide_run_never_cuts_its_places_short() {
    let n = 300usize;
    let ids: Vec<ElementId> = (0..n as u32).flat_map(|i| [i % 150 % 7, 1 << 29, i % 150]).collect();
    let values: Vec<f64> = (0..n).map(|i| i as f64 + 1.0).collect();
    let wide = wide_run::<usize>(ids.clone(), values.clone(), 3);
    let four = wide_run::<u32>(ids.clone(), values.clone(), 3);
    assert_eq!(wide.len(), 150);
    assert_eq!(four.len(), 150);
    let cells = |r: &Run| {
        (0..r.len())
            .map(|i| {
                (
                    match r.key(i) {
                        Key::Wide(k) => k.to_vec(),
                        Key::Narrow(_) => unreachable!(),
                    },
                    r.values.get(i),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(cells(&wide), cells(&four));
    // The later of two cells of a key.
    assert!(cells(&wide).iter().any(|(_, v)| *v == 300.0));
    let cut = std::panic::catch_unwind(|| wide_run::<u8>(ids.clone(), values.clone(), 3));
    assert!(cut.is_err(), "300 places in a byte");
}

/// A loader told how many cells come ([`Loader::expect_numbers`]) makes
/// room for a store without packed keys once: the ids and values do not
/// grow by doubling as they come (memory audit 7).
#[test]
fn a_wide_loader_told_its_cells_makes_room_once() {
    let caps = [1usize << 30; 5];
    let mut l = CellStore::loader(5, &caps);
    let key = |i: u32| [i % 7, 1 << 29, i, 3, i / 3];
    l.expect_numbers(3000);
    let (ids, values) = (l.wide.as_ptr(), l.wide_values.as_ptr());
    assert_eq!((l.wide.capacity(), l.wide_values.capacity()), (15_000, 3000));
    for i in 0..3000u32 {
        l.push_number(&key(i), f64::from(i) + 0.5);
    }
    assert_eq!((l.wide.capacity(), l.wide_values.capacity()), (15_000, 3000));
    assert_eq!((l.wide.as_ptr(), l.wide_values.as_ptr()), (ids, values), "not moved");
    // More cells than were said are taken too.
    l.push_number(&key(3000), 7.0);
    let s = l.finish();
    assert_eq!(s.numeric_len(), 3001);
    assert_eq!(s.get_number(&key(2999)), 2999.5);
    assert_eq!(s.get_number(&key(3000)), 7.0);
    // A count no machine holds asks for nothing.
    let mut l = CellStore::loader(5, &caps);
    l.expect_numbers(u64::MAX);
    assert_eq!(l.wide.capacity(), 0);
    l.push_number(&key(1), 1.0);
    assert_eq!(l.finish().get_number(&key(1)), 1.0);
}

/// A wide loader's cells are put in key order where they lie (a copy of
/// all of them in key order was made beside them: memory audit 27), cells
/// in key order are taken as they are, and the later cell of a key stays.
#[test]
fn a_wide_run_is_put_in_order_where_its_cells_lie() {
    let n = 5000u32;
    let key = |i: u32| [i % 11, 1 << 29, i.wrapping_mul(2_654_435_761) % 100_003];
    let cells_of = |r: &Run| -> Vec<(Vec<ElementId>, f64)> {
        (0..r.len())
            .map(|i| match r.key(i) {
                Key::Wide(k) => (k.to_vec(), r.values.get(i)),
                Key::Narrow(_) => unreachable!(),
            })
            .collect()
    };
    let flat_of = |r: &Run| match &r.keys {
        RunKeys::Wide(_, flat) => flat.as_ptr(),
        RunKeys::Narrow(_) => unreachable!(),
    };
    // No order, each key once.
    let ids: Vec<ElementId> = (0..n).flat_map(key).collect();
    let values: Vec<f64> = (0..n).map(|i| f64::from(i) + 1.0).collect();
    let mut want: Vec<(Vec<ElementId>, f64)> = (0..n).map(|i| (key(i).to_vec(), f64::from(i) + 1.0)).collect();
    want.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(want.windows(2).all(|w| w[0].0 < w[1].0), "each key once");
    let at = ids.as_ptr();
    let run = wide_run::<u32>(ids, values, 3);
    assert_eq!(cells_of(&run), want);
    assert_eq!(flat_of(&run), at, "the ids where they lay");
    // In key order already.
    let ids: Vec<ElementId> = want.iter().flat_map(|(k, _)| k.clone()).collect();
    let at = ids.as_ptr();
    let run = wide_run::<usize>(ids, want.iter().map(|(_, v)| *v).collect(), 3);
    assert_eq!(cells_of(&run), want);
    assert_eq!(flat_of(&run), at);
    // Keys written again (every third, and one three times): the last stays.
    let again: Vec<u32> = (0..n).chain((0..n).step_by(3)).chain([6, 6]).collect();
    let ids: Vec<ElementId> = again.iter().flat_map(|&i| key(i)).collect();
    let values: Vec<f64> = (0..again.len()).map(|p| p as f64 + 0.5).collect();
    let mut last = std::collections::BTreeMap::new();
    for (p, &i) in again.iter().enumerate() {
        last.insert(key(i).to_vec(), p as f64 + 0.5);
    }
    let run = wide_run::<u32>(ids, values, 3);
    assert_eq!(cells_of(&run), last.into_iter().collect::<Vec<_>>());
}

/// A loader told how many cells come grows the run it builds of them to
/// what its blocks so far project for all of them, not by doubling (memory
/// audit 7); not told, it grows as before.
#[test]
fn a_loader_told_its_cells_grows_the_run_by_projection() {
    let n = LOAD_CHUNK * 2 + 1000;
    let caps = [1usize << 12, 1 << 12, 1 << 12];
    // (In key order, at uneven distances: keys that take words.)
    let cell = |i: usize| {
        let i = i * 4001 + i.wrapping_mul(2_654_435_761) % 4001;
        [(i % 4096) as ElementId, ((i / 4096) % 4096) as ElementId, (i / 4096 / 4096) as ElementId]
    };
    // The room for key words when the first cells are in the run (the
    // loader adds them a million at a time), the words they took, the most
    // room held and the finished run's words.
    let load = |told: bool| {
        let mut l = CellStore::loader(3, &caps);
        if told {
            l.expect_numbers(n as u64);
        }
        let (mut first, mut most) = (None, 0);
        for i in 0..n {
            l.push_number(&cell(i), (i % 97 + 1) as f64);
            if let Some(b) = &l.builder {
                let r = room(&b.keys.words);
                first.get_or_insert((r, b.keys.words.len()));
                most = most.max(r);
            }
        }
        let s = l.finish();
        assert_eq!(s.run_lengths(), vec![n]);
        assert_eq!(s.get_number(&cell(n - 1)), ((n - 1) % 97 + 1) as f64);
        let RunKeys::Narrow(k) = &s.runs[0].keys else { unreachable!() };
        assert_eq!(room(&k.words), k.words.len());
        (first.unwrap(), most, k.words.len())
    };
    let ((room_first, words_first), most, words) = load(true);
    assert!(words_first > 100_000, "{words_first}");
    // Room for all the cells said from the first of them on, and no more.
    assert!(room_first >= words, "room {room_first} for {words} words");
    assert!(most <= words + words / 8 + 2 * BLOCK, "room {most} for {words} words");
    assert_eq!(most, room_first, "grown once");
    // Not told: by doubling, as the cells come.
    let ((room_first, _), ..) = load(false);
    assert!(room_first < words, "room {room_first} for {words} words");
}

/// A wide run put in order where its cells lie holds what a copy of the
/// cells sorted beside them (the way it was built before) holds: every key
/// once, in key order, with the value of its last cell, for cells in random
/// order with keys written again and again (twice, many times, next to each
/// other and far apart, across the cycles of the reordering), of one, two
/// and three ids, at every length up to a few hundred.
#[test]
fn a_wide_run_put_in_order_where_it_lies_keeps_the_last_cell_of_each_key() {
    let reference = |ids: &[ElementId], values: &[f64], a: usize| -> Vec<(Vec<ElementId>, f64)> {
        let mut last = std::collections::BTreeMap::new();
        for (i, &v) in values.iter().enumerate() {
            last.insert(ids[i * a..(i + 1) * a].to_vec(), v);
        }
        last.into_iter().collect()
    };
    let cells_of = |r: &Run| -> Vec<(Vec<ElementId>, f64)> {
        (0..r.len())
            .map(|i| match r.key(i) {
                Key::Wide(k) => (k.to_vec(), r.values.get(i)),
                Key::Narrow(_) => unreachable!(),
            })
            .collect()
    };
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut cases = 0;
    for arity in 1..=3usize {
        for n in (0..64).chain([100, 255, 256, 257, 500]) {
            // Few keys (many repeats) to many (few repeats).
            for keys in [1u64, 2, 3, n as u64 / 4 + 1, n as u64 + 1, 1 << 20] {
                let mut ids = Vec::with_capacity(n * arity);
                for _ in 0..n {
                    let k = rnd(keys);
                    // (Digits of the key, the first taking what is left.)
                    for d in 0..arity {
                        let digit = k >> (4 * (arity - 1 - d));
                        ids.push((if d == 0 { digit } else { digit & 15 }) as ElementId);
                    }
                }
                let values: Vec<f64> = (0..n).map(|i| i as f64 + 1.0).collect();
                let want = reference(&ids, &values, arity);
                let four = wide_run::<u32>(ids.clone(), values.clone(), arity);
                assert_eq!(cells_of(&four), want, "arity {arity}, {n} cells, {keys} keys");
                let wide = wide_run::<usize>(ids, values, arity);
                assert_eq!(cells_of(&wide), want, "arity {arity}, {n} cells, {keys} keys");
                cases += 1;
            }
        }
    }
    assert!(cases > 300);
}
