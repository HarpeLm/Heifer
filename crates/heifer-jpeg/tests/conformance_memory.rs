//! The limits come before the allocations. Alone in its program, as it measures the memory of the
//! whole process; only Linux says how much that is.

mod libjpeg_support;

use heifer_jpeg::{Error, Options, decode_samples_with_options, decode_with_options};
use libjpeg_support::builder::{EOI, SOI, sof, sos, tables};
use libjpeg_support::{Content, cjpeg, has, picture};

/// A line of `/proc/self/status`, in bytes: `VmPeak` for the addresses, `VmHWM` for what was used.
fn memory(name: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(name))?;
    let kilobytes = line.split_whitespace().nth(1)?;
    Some(kilobytes.parse::<u64>().ok()? * 1024)
}

/// Makes `VmHWM` start again from what is used now.
fn reset() -> bool {
    std::fs::write("/proc/self/clear_refs", "5").is_ok()
}

#[test]
fn limits_before_allocations() {
    let Some(before) = memory("VmPeak") else {
        eprintln!("skipped: no /proc/self/status");
        return;
    };
    let mut options = Options::new();
    options.max_threads = 1;
    // 13 GB of samples, and four times that of coefficients.
    let components = [(1, 1, 1), (2, 1, 1), (3, 1, 1)];
    for marker in [0xC0, 0xC2] {
        let frame = sof(marker, 65535, 65535, &components);
        let scan = sos(&[1, 2, 3], 0, if marker == 0xC0 { 63 } else { 0 }, 0);
        let file = [&SOI[..], &tables(1), &frame, &scan, &[0; 20], &EOI].concat();
        for max_pixels in [1 << 28, u64::MAX] {
            options.max_pixels = max_pixels;
            let result = decode_samples_with_options(&file, &options);
            assert_eq!(result, Err(Error::Limits));
        }
    }
    let grown = memory("VmPeak").unwrap() - before;
    assert!(grown < 64 << 20, "{grown} bytes were reserved");

    if !has("cjpeg") || !reset() {
        return;
    }
    // Files that decode with enough memory: whatever the limit, no more than that is used.
    for args in [
        &["-optimize"][..],
        &["-progressive"],
        &["-progressive", "-sample", "1x1"],
        &["-sample", "4x1"],
    ] {
        let source = picture(2000, 1500, 3, Content::Photo);
        let file = cjpeg(args, &source).unwrap();
        drop(source);
        let mut opened = 0;
        for megabytes in [1, 4, 9, 12, 16, 24, 32, 48, 64, 128, 4096] {
            for threads in [1, 4] {
                let mut options = Options::new();
                options.max_alloc = megabytes << 20;
                options.max_threads = threads;
                for rgba in [false, true] {
                    assert!(reset());
                    let before = memory("VmHWM").unwrap();
                    let result = if rgba {
                        decode_with_options::<u8>(&file, &options).map(drop)
                    } else {
                        decode_samples_with_options(&file, &options).map(drop)
                    };
                    let used = memory("VmHWM").unwrap().saturating_sub(before);
                    let name = format!("{args:?}, {megabytes} MB, {threads} threads, {rgba}");
                    match result {
                        Ok(()) => opened += 1,
                        Err(error) => assert_eq!(error, Error::Limits, "{name}"),
                    }
                    // The stacks of the threads and what the allocator keeps.
                    let allowed = options.max_alloc + (4 << 20);
                    assert!(used <= allowed, "{name}: {used} bytes");
                }
            }
        }
        // 128 MB is four times the RGBA image and the coefficients: enough for any method.
        assert!(opened >= 8, "{args:?}: only {opened} decodes");
    }
}
