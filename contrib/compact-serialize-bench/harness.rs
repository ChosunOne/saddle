use std::env::args;
use std::hint::black_box;
#[cfg(not(count_heap))]
use std::time::Instant;

use serde_json::json;

use provider::{Contribution, Image, Item, Part, ToolCall, ToolResult};

mod baseline;
mod current;

#[allow(
    dead_code,
    reason = "stand-ins retain fields the serializer does not read"
)]
mod provider {
    use serde_json::Value;

    pub struct ToolCall {
        pub id: String,
        pub name: String,
        pub input: Result<Value, String>,
    }

    pub enum Part {
        Text(String),
        Call(ToolCall),
        Image(Image),
        Native { api: u8, block: Value },
    }

    pub struct ToolResult {
        pub provenance: Option<Box<()>>,
        pub id: String,
        pub content: String,
        pub is_error: bool,
        pub images: Vec<Image>,
        pub diff: Option<String>,
    }

    pub struct Contribution {
        pub content: String,
    }

    pub enum Item {
        Contribution(Box<Contribution>),
        User(String),
        Attached { text: String, images: Vec<Image> },
        Assistant(Vec<Part>),
        ToolResults(Vec<ToolResult>),
        Summary(String),
    }

    pub struct Image {
        pub media_type: String,
        pub data: String,
        pub name: String,
        pub width: u32,
        pub height: u32,
    }
}

#[cfg(count_heap)]
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::Relaxed;

    static LIVE: AtomicUsize = AtomicUsize::new(0);
    static PEAK: AtomicUsize = AtomicUsize::new(0);

    struct CountingAllocator;

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    fn grow(size: usize) {
        PEAK.fetch_max(LIVE.fetch_add(size, Relaxed) + size, Relaxed);
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                grow(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size(), Relaxed);
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
            let result = unsafe { System.realloc(ptr, layout, new) };
            if !result.is_null() {
                if new >= layout.size() {
                    grow(new - layout.size());
                } else {
                    LIVE.fetch_sub(layout.size() - new, Relaxed);
                }
            }
            result
        }
    }

    pub fn measure(f: impl FnOnce() -> String) -> usize {
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        let output = f();
        let incremental = PEAK.load(Relaxed) - before;
        drop(output);
        assert_eq!(LIVE.load(Relaxed), before);
        incremental
    }
}

const TURNS: usize = 2_000;
const MOSTLY_DROPPED: usize = 250_000;
const OMITTED: &str = "[The oldest messages were left out to fit.]\n\n";
const SERIALIZERS: [fn(&[Item], usize) -> String; 2] = [baseline::serialize, current::serialize];

fn image(i: usize) -> Image {
    Image {
        name: format!("diagram-{i}.png"),
        width: 640,
        height: 480,
        media_type: "image/png".into(),
        data: String::new(),
    }
}

fn turn(i: usize) -> [Item; 6] {
    [
        Item::Summary(format!(
            "old summary {i}: {}",
            "Previous findings. ".repeat(35)
        )),
        Item::Contribution(Box::new(Contribution {
            content: format!("fact {i}: {}", "File is present. ".repeat(30)),
        })),
        Item::User(format!(
            "prompt {i}: {}\t\n",
            "Inspect and summarize. ".repeat(40)
        )),
        Item::Attached {
            text: format!("attachment {i}: {}", "See the diagram. ".repeat(30)),
            images: vec![image(i)],
        },
        Item::Assistant(vec![
            Part::Text(format!(
                "reply {i}: {}",
                "Working through the output. ".repeat(115)
            )),
            Part::Text(" \t\n".into()),
            Part::Call(ToolCall {
                id: format!("read-{i}"),
                name: "read".into(),
                input: Ok(json!({"path": format!("notes/{i}.md"), "limit": 40})),
            }),
            Part::Call(ToolCall {
                id: format!("raw-{i}"),
                name: "raw".into(),
                input: Err("é🙂".repeat(100)),
            }),
            Part::Image(image(i)),
            Part::Native {
                api: 0,
                block: json!({"text": "not emitted"}),
            },
        ]),
        Item::ToolResults(vec![
            ToolResult {
                provenance: None,
                id: format!("read-{i}"),
                content: "Result line with text and Unicode π.\n".repeat(96),
                is_error: false,
                images: Vec::new(),
                diff: None,
            },
            ToolResult {
                provenance: None,
                id: format!("raw-{i}"),
                content: "invalid input  \n".into(),
                is_error: true,
                images: Vec::new(),
                diff: None,
            },
        ]),
    ]
}

fn equivalent(items: &[Item], budget: usize) -> String {
    let baseline = baseline::serialize(items, budget);
    let current = current::serialize(items, budget);
    assert!(
        baseline == current,
        "serializer bytes differ at budget {budget}"
    );
    baseline
}

fn check_edges() {
    assert!(equivalent(&[], 0).is_empty());
    let cases = [
        Item::Assistant(Vec::new()),
        Item::User("prefix \n".into()),
        Item::ToolResults(Vec::new()),
        Item::Assistant(vec![Part::Text(" \n".into())]),
        Item::User("é🙂\n".into()),
    ];
    for start in 0..cases.len() {
        for end in start + 1..=cases.len() {
            for budget in 0..=64 {
                equivalent(&cases[start..end], budget);
            }
        }
    }
}

#[cfg(not(count_heap))]
fn measure(items: &[Item], budget: usize, samples: usize, batch: usize) {
    let run = |which: usize| {
        let serialize = SERIALIZERS[which];
        let start = Instant::now();
        for _ in 0..batch {
            drop(black_box(serialize(black_box(items), black_box(budget))));
        }
        start.elapsed().as_secs_f64() * 1_000.0 / batch as f64
    };
    for _ in 0..3 {
        for which in 0..2 {
            black_box(run(which));
        }
    }
    let mut times = [Vec::with_capacity(samples), Vec::with_capacity(samples)];
    for i in 0..samples {
        for which in [i % 2, 1 - i % 2] {
            times[which].push(run(which));
        }
    }
    for (name, values) in ["baseline", "current"].into_iter().zip(&mut times) {
        values.sort_by(f64::total_cmp);
        let median = (values[(samples - 1) / 2] + values[samples / 2]) / 2.0;
        println!(
            "  {name}: {median:.6} ms/call (min={:.6}, max={:.6})",
            values[0],
            values[samples - 1]
        );
    }
}

#[cfg(count_heap)]
fn measure(items: &[Item], budget: usize, _samples: usize, _batch: usize) {
    for (name, serialize) in ["baseline", "current"].into_iter().zip(SERIALIZERS) {
        let peak = heap::measure(|| black_box(serialize(black_box(items), black_box(budget))));
        println!("  {name}: {peak} bytes incremental peak heap");
    }
}

fn main() {
    let mut arguments = args().skip(1);
    let samples: usize = arguments.next().and_then(|x| x.parse().ok()).unwrap_or(15);
    let batch: usize = arguments.next().and_then(|x| x.parse().ok()).unwrap_or(5);
    check_edges();
    let items: Vec<_> = (0..TURNS).flat_map(turn).collect();
    let fit = baseline::serialize(&items, usize::MAX).len() + 2;
    let full = equivalent(&items, fit);
    assert!(!full.starts_with(OMITTED));
    let full_len = full.len();
    drop(full);
    let dropped = equivalent(&items, MOSTLY_DROPPED);
    let Some(suffix) = dropped.strip_prefix(OMITTED) else {
        panic!("fixture should exceed the mostly-dropped budget");
    };
    let kept = suffix.split("\n\n").count();
    let dropped_len = dropped.len();
    drop(dropped);
    println!(
        "mostly dropped: {} of {} items kept, budget {MOSTLY_DROPPED}, {dropped_len} output bytes; byte-identical",
        kept,
        items.len()
    );
    measure(&items, MOSTLY_DROPPED, samples, batch);
    println!(
        "all fit: {} items, budget {fit}, {full_len} output bytes; byte-identical",
        items.len()
    );
    measure(&items, fit, samples, batch);
}
