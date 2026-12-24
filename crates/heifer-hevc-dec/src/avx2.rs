//! AVX2 chosen at run time.

/// Runs `f`, compiled for AVX2 if the processor has it. `f` must be `#[inline(always)]`.
#[inline(always)]
pub(crate) fn with_avx2<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(target_arch = "x86_64")]
    {
        use fearless_simd::{Level, Simd};
        static LEVEL: std::sync::LazyLock<Level> = std::sync::LazyLock::new(Level::new);
        #[inline(never)]
        fn without<R>(f: impl FnOnce() -> R) -> R {
            f()
        }
        match LEVEL.as_avx2() {
            Some(avx2) => avx2.vectorize(f),
            None => without(f),
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    f()
}
