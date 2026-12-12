pub fn limit_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        const LARGE: i32 = 128 * 1024;
        libc::mallopt(libc::M_ARENA_MAX, 2);
        // Setting the thresholds also stops glibc from raising them by itself.
        libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE);
        libc::mallopt(libc::M_TRIM_THRESHOLD, LARGE);
    }
}

pub fn return_unused() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}
