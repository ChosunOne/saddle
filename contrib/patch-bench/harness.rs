use std::hint::black_box;
#[cfg(heap)]
mod heap {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };
    pub struct Count;
    pub static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);
    fn add(bytes: usize) {
        PEAK.fetch_max(LIVE.fetch_add(bytes, Relaxed) + bytes, Relaxed);
    }
    unsafe impl GlobalAlloc for Count {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                add(layout.size())
            }
            ptr
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size(), Relaxed);
            unsafe { System.dealloc(ptr, layout) };
        }
    }
    #[global_allocator]
    static ALLOCATOR: Count = Count;
    pub fn peak(f: impl FnOnce()) -> usize {
        let base = LIVE.load(Relaxed);
        PEAK.store(base, Relaxed);
        f();
        PEAK.load(Relaxed) - base
    }
}
macro_rules! bench {
    ($kind:ident,$path:literal) => {
        mod $kind {
            include!($path);
            pub fn run(text: &str, patch: &str) -> Result<String, String> {
                match &parse(patch)?[0] {
                    Op::Update { hunks, .. } => apply(text, hunks),
                    _ => unreachable!(),
                }
            }
        }
    };
}
bench!(old, "patch_old.rs");
bench!(new, "patch_new.rs");
fn main() {
    let text = "abcde\n".repeat(4096);
    let patch = format!(
        "*** Update File: x\n@@\n{}-abcde\n+def\n",
        " abcde\n".repeat(1023)
    );
    assert_eq!(old::run(&text, &patch), new::run(&text, &patch));
    #[cfg(heap)]
    println!(
        "allocator peak {} -> {} requested bytes",
        heap::peak(|| drop(black_box(old::run(&text, &patch)))),
        heap::peak(|| drop(black_box(new::run(&text, &patch))))
    );
    #[cfg(not(heap))]
    time(&text, &patch);
}

#[cfg(not(heap))]
fn time(text: &str, patch: &str) {
    use std::time::Instant;

    let mut a = vec![];
    let mut b = vec![];
    for i in 0..21 {
        type Run = fn(&str, &str) -> Result<String, String>;
        for (run, samples) in if i % 2 == 0 {
            [(old::run as Run, &mut a), (new::run, &mut b)]
        } else {
            [(new::run as Run, &mut b), (old::run, &mut a)]
        } {
            let start = Instant::now();
            drop(black_box(run(black_box(text), black_box(patch))));
            samples.push(start.elapsed());
        }
    }
    a.sort();
    b.sort();
    println!("{:?} -> {:?}", a[10], b[10]);
}
