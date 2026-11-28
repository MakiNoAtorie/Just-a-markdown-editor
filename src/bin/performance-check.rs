use mdmaki::{
    core::{buffer::Document, config::Settings, markdown::BlockIndex},
    platform,
    render::{CpuRenderer, Rect},
    ui::editor::EditorView,
};
use ropey::{Rope, RopeBuilder};
use std::{
    collections::{hash_map::DefaultHasher, HashSet},
    hash::{Hash, Hasher},
    hint::black_box,
    time::Instant,
};

const WARMUP: usize = 20;
const SAMPLES: usize = 400;
// The gate uses p99, so one scheduler hiccup on a shared machine cannot fail it.
// The max cap catches rare but large stalls.
const EDIT_P99_MS: f64 = 5.0;
const EDIT_MAX_MS: f64 = 20.0;
const SCROLL_P99_MS: f64 = 1000. / 60.;
const SCROLL_MAX_MS: f64 = 4. * 1000. / 60.;

struct Timing {
    edit_p50: f64,
    edit_p99: f64,
    edit_max: f64,
    scroll_p99: f64,
    scroll_max: f64,
}
impl Timing {
    fn passed(&self) -> bool {
        self.edit_p99 < EDIT_P99_MS
            && self.edit_max < EDIT_MAX_MS
            && self.scroll_p99 < SCROLL_P99_MS
            && self.scroll_max < SCROLL_MAX_MS
    }
}
fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}
fn percentile(samples: &mut [f64], fraction: f64) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[((samples.len() - 1) as f64 * fraction).ceil() as usize]
}
const WORDS: [&str; 8] = [
    "ordinary", "fairly", "**bold**", "*italic*", "`code`", "[a link](https://example.org)", "long", "words",
];
/// Deterministic text that never repeats, so a shifted chunk cannot match an older tile by chance.
fn fixture(size: usize, single_line: bool) -> Rope {
    let mut builder = RopeBuilder::new();
    let mut remaining = size;
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut counter = 0;
    while remaining > 0 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let word = WORDS[(state >> 60) as usize % WORDS.len()];
        let unit = if single_line {
            format!("{word} text{counter} ")
        } else {
            format!("# Section {counter}\n\nA paragraph {word} with **bold**, *italic*, [a link](https://example.org), and `code`.\n\n- [ ] A task {counter}\n\n")
        };
        let bytes = remaining.min(unit.len());
        builder.append(&unit[..bytes]);
        remaining -= bytes;
        counter += 1;
    }
    builder.finish()
}
fn run(size: usize, single_line: bool, width: u32, height: u32) -> Timing {
    let mut document = Document::new(fixture(size, single_line));
    let mut fonts = platform::font_system();
    let mut view = EditorView::default();
    let mut renderer = CpuRenderer::default();
    renderer.resize(width, height);
    let rect = Rect {
        x: 36,
        y: 42,
        width: width - 72,
        height: height - 90,
    };
    let settings = Settings::default();
    let mut blocks = BlockIndex::default();
    blocks.update(&document.text, 0);
    let mut output = vec![0; width as usize * height as usize];
    let mut edits = Vec::new();
    let mut scrolls = Vec::new();
    let mut seen = HashSet::new();
    for iteration in 0..SAMPLES + WARMUP {
        let start = Instant::now();
        // The inserted letter changes, and the text only grows, so the edited tile is always new.
        document.insert(&char::from(b'a' + (iteration % 26) as u8).to_string());
        blocks.update_range(&document.text, document.changed.clone());
        view.layout(&document, &blocks, &settings, &mut fonts, rect);
        view.paint(&document, &mut fonts, &mut renderer);
        output.copy_from_slice(renderer.pixels());
        black_box(&output);
        let _ = renderer.damage();
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        // Sanity check: the tile cache is keyed by tile text. A tile text that was never seen
        // before cannot come from the cache, so this edit had to parse and shape it.
        let fresh = view.tiles.iter().filter(|tile| seen.insert(hash(&tile.preview.text))).count();
        assert!(fresh > 0, "Edit {iteration} did not produce a new tile");
        if iteration >= WARMUP {
            edits.push(elapsed);
        }
    }
    for iteration in 0..SAMPLES + WARMUP {
        let start = Instant::now();
        view.scroll(&document, 3);
        view.layout(&document, &blocks, &settings, &mut fonts, rect);
        view.paint(&document, &mut fonts, &mut renderer);
        output.copy_from_slice(renderer.pixels());
        black_box(&output);
        let _ = renderer.damage();
        if iteration >= WARMUP {
            scrolls.push(start.elapsed().as_secs_f64() * 1000.);
        }
    }
    assert_eq!(edits.len(), SAMPLES);
    assert_eq!(scrolls.len(), SAMPLES);
    let result = Timing {
        edit_p50: percentile(&mut edits, 0.50),
        edit_p99: percentile(&mut edits, 0.99),
        edit_max: percentile(&mut edits, 1.0),
        scroll_p99: percentile(&mut scrolls, 0.99),
        scroll_max: percentile(&mut scrolls, 1.0),
    };
    println!(
        "{size} bytes, single_line={single_line}, {width}x{height}: edit p50={:.3} ms, p99={:.3} ms, max={:.3} ms; scroll p99={:.3} ms, max={:.3} ms",
        result.edit_p50, result.edit_p99, result.edit_max, result.scroll_p99, result.scroll_max
    );
    result
}
fn main() {
    println!(
        "Bounded viewport + edit + parse + shape + CPU raster + framebuffer copy (release build)"
    );
    println!(
        "Native OS presentation, IME interaction, and true cold startup require the separate window checks."
    );
    let mut pass = true;
    let mut rows = Vec::new();
    for (size, single_line) in [
        (1024 * 1024, false),
        (100 * 1024 * 1024, false),
        (10 * 1024 * 1024, true),
    ] {
        for (width, height) in [(1100, 760), (2560, 1440)] {
            let r = run(size, single_line, width, height);
            pass &= r.passed();
            rows.push(format!(
                "{{\"bytes\":{size},\"single_line\":{single_line},\"width\":{width},\"height\":{height},\"edit_p50_ms\":{:.4},\"edit_p99_ms\":{:.4},\"edit_max_ms\":{:.4},\"scroll_p99_ms\":{:.4},\"scroll_max_ms\":{:.4}}}",
                r.edit_p50, r.edit_p99, r.edit_max, r.scroll_p99, r.scroll_max
            ));
        }
    }
    std::fs::write(
        "performance-results.json",
        format!(
            "{{\"processing_gate_passed\":{pass},\"samples\":{SAMPLES},\"results\":[{}]}}\n",
            rows.join(",")
        ),
    )
    .expect("Write performance report");
    if !pass {
        eprintln!("Stage-one processing gate has NOT passed. Do not proceed to later stages.");
        std::process::exit(1);
    }
}
