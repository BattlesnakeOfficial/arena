use super::{
    BoardArt, CLIP_FRAME_DELAY_CS, CLIP_QUANT_SPEED, CLIP_SIDE, encode_clip_gif, encode_gif,
    frame_rgba, gif_encode,
};
use color_eyre::eyre::{Context as _, bail};
fn legacy_encode(
    arts: &[BoardArt],
    width: u16,
    height: u16,
    timing: Option<(u16, u16)>,
) -> cja::Result<Vec<u8>> {
    if arts.is_empty() {
        bail!("Cannot encode a clip with no frames");
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut bytes, width, height, &[])
            .wrap_err("Failed to create clip GIF encoder")?;
        if timing.is_some() {
            encoder
                .set_repeat(gif::Repeat::Infinite)
                .wrap_err("Failed to set clip GIF repeat")?;
        }
        for (i, art) in arts.iter().enumerate() {
            let mut rgba = frame_rgba(art, width, height)?;
            let mut frame = gif::Frame::from_rgba_speed(width, height, &mut rgba, CLIP_QUANT_SPEED);
            frame.delay = timing.map_or(
                0,
                |(regular, last)| if i + 1 == arts.len() { last } else { regular },
            );
            encoder
                .write_frame(&frame)
                .wrap_err("Failed to write clip GIF frame")?;
        }
        encoder.into_inner()?;
    }
    Ok(bytes)
}

use crate::components::snake_board::Board;
use std::{io::Write, path::Path};

struct Display<'a> {
    reader: gif::Decoder<&'a [u8]>,
    screen: Vec<u8>,
}
impl<'a> Display<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let reader = opts.read_info(bytes).unwrap();
        let screen = vec![0; usize::from(reader.width()) * usize::from(reader.height()) * 4];
        Self { reader, screen }
    }
    fn next(&mut self) -> Option<u16> {
        let w = usize::from(self.reader.width());
        let h = usize::from(self.reader.height());
        let f = self.reader.read_next_frame().unwrap()?;
        assert!(matches!(
            f.dispose,
            gif::DisposalMethod::Keep | gif::DisposalMethod::Any
        ));
        let [x, y, r, b] = [f.left, f.top, f.width, f.height].map(usize::from);
        assert!(x + r <= w && y + b <= h);
        assert_eq!(f.buffer.len(), 4 * r * b);
        for (j, row) in f.buffer.chunks_exact(4 * r).enumerate() {
            let start = 4 * ((j + y) * w + x);
            for (p, q) in self.screen[start..]
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(row.as_chunks::<4>().0)
            {
                if q[3] != 0 {
                    p.copy_from_slice(q);
                }
            }
        }
        Some(f.delay)
    }
}
type Snapshots = (u16, u16, Vec<(u16, Vec<u8>)>);
pub(crate) fn decode_gif(bytes: &[u8]) -> Snapshots {
    let mut d = Display::new(bytes);
    let mut frames = vec![];
    while let Some(delay) = d.next() {
        frames.push((delay, d.screen.clone()));
    }
    (d.reader.width(), d.reader.height(), frames)
}

#[derive(Default)]
struct Diff {
    sum: [u64; 4],
    max: [u8; 4],
}
fn diff(a: &[u8], b: &[u8]) -> Diff {
    assert_eq!(a.len(), b.len());
    let mut d = Diff::default();
    for (i, (&x, &y)) in a.iter().zip(b).enumerate() {
        let v = x.abs_diff(y);
        d.sum[i % 4] += u64::from(v);
        d.max[i % 4] = d.max[i % 4].max(v);
    }
    assert_eq!(d.max[3], 0);
    d
}
impl Diff {
    fn close(&self, pixels: usize) {
        assert!(
            self.sum.iter().all(|&s| s <= 3 * pixels as u64),
            "{:?} / {pixels}",
            self.sum
        );
    }
    fn score(&self) -> u64 {
        self.sum.iter().sum()
    }
}
pub(crate) fn matches_turn(actual: &[u8], refs: &[Vec<u8>], i: usize) {
    let d = diff(actual, &refs[i]);
    d.close(actual.len() / 4);
    for (j, r) in refs.iter().enumerate() {
        if i != j {
            assert_ne!(r, &refs[i], "indistinguishable controls {i} and {j}");
            assert!(
                d.score() < diff(actual, r).score(),
                "expected {i}, rival {j}"
            );
        }
    }
}

fn center(art: &BoardArt, w: u16, h: u16, cell: (i32, i32)) -> Option<usize> {
    if !(0..art.width).contains(&cell.0) || !(0..art.height).contains(&cell.1) {
        return None;
    }
    let board = Board::new(art.width, art.height);
    let side = f32::from(w.min(h));
    let room = side - 2. * (side * 0.035);
    let scale = (room / board.px_width as f32).min(room / board.px_height as f32);
    let (cx, cy) = board.center(cell);
    let map = |n: u16, span: i32, c: f64| {
        let v = ((f32::from(n) - side) / 2. + (side - span as f32 * scale) / 2. + c as f32 * scale)
            .round();
        assert!((0.0..f32::from(n)).contains(&v));
        v as usize
    };
    Some(4 * (map(h, board.px_height, cy) * usize::from(w) + map(w, board.px_width, cx)))
}

fn probes(art: &BoardArt, w: u16, h: u16, raw: &[u8], shown: &[u8]) -> Vec<usize> {
    art.snakes
        .iter()
        .map(|s| {
            let c = s.color.to_color_u8();
            let fill = [c.red(), c.green(), c.blue(), 255];
            s.body
                .iter()
                .filter(|&&cell| {
                    let Some(k) = center(art, w, h, cell) else {
                        return false;
                    };
                    if raw[k..k + 4] != fill {
                        return false;
                    }
                    assert_eq!(shown[k..k + 4], fill);
                    true
                })
                .count()
        })
        .collect()
}

fn fixture(name: &str) -> serde_json::Value {
    serde_json::from_slice(
        &std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name),
        )
        .unwrap(),
    )
    .unwrap()
}
fn boards(data: &serde_json::Value, w: i32, h: i32) -> Vec<BoardArt> {
    let frames: Vec<crate::engine_models::EngineGameFrame> =
        serde_json::from_value(data["Frames"].clone()).unwrap();
    frames
        .iter()
        .map(|f| crate::routes::og::board(w, h, Some(f), true))
        .collect()
}

fn reference(raw: &[u8], palette: &gif_encode::Palette) -> Vec<u8> {
    let mut cache = std::collections::HashMap::new();
    raw.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let c = *cache.entry(p).or_insert_with(|| {
                *palette
                    .colors()
                    .iter()
                    .min_by_key(|q| {
                        (0..3)
                            .map(|k| i32::from(p[k].abs_diff(q[k])).pow(2))
                            .sum::<i32>()
                    })
                    .unwrap()
            });
            [c[0], c[1], c[2], 255]
        })
        .collect()
}

fn bounds(prev: &[u8], now: &[u8], w: u16, h: u16) -> [u16; 4] {
    if prev.is_empty() {
        return [0, 0, w, h];
    }
    let mut xs = vec![];
    let mut ys = vec![];
    for (i, (a, b)) in prev
        .as_chunks::<4>()
        .0
        .iter()
        .zip(now.as_chunks::<4>().0)
        .enumerate()
    {
        if a != b {
            xs.push(u16::try_from(i % usize::from(w)).unwrap());
            ys.push(u16::try_from(i / usize::from(w)).unwrap());
        }
    }
    if xs.is_empty() {
        return [0, 0, 1, 1];
    }
    let x = *xs.iter().min().unwrap();
    let y = *ys.iter().min().unwrap();
    [
        x,
        y,
        xs.iter().max().unwrap() - x + 1,
        ys.iter().max().unwrap() - y + 1,
    ]
}
#[test]
fn fixture_composition() {
    let arts = boards(&fixture("exporter-native-04e473b4.json"), 11, 11);
    assert_eq!(arts.len(), 23);
    let timing = Some((8, 200));
    gif_encode::COUNTS.set((0, 0));
    let bytes = encode_gif(&arts, 224, 224, timing).unwrap();
    assert_eq!(gif_encode::COUNTS.get(), (1, 1));
    let pal =
        gif_encode::Palette::build(arts.len(), 224, 224, &gif_encode::fills(&arts), &mut |i| {
            frame_rgba(&arts[i], 224, 224)
        })
        .unwrap();
    let legacy = legacy_encode(&arts, 224, 224, timing).unwrap();
    let mut old = Display::new(&legacy);
    let mut display = Display::new(&bytes);
    let mut reader = gif::DecodeOptions::new()
        .read_info(bytes.as_slice())
        .unwrap();
    let table = reader.global_palette().unwrap();
    assert!(table.starts_with(pal.colors().as_flattened()));
    assert!(table[3 * pal.len()..].iter().all(|&x| x == 0));
    let mut prev = vec![];
    let mut area = 0;
    for (i, art) in arts.iter().enumerate() {
        let raw = frame_rgba(art, 224, 224).unwrap();
        let expected = reference(&raw, &pal);
        let f = reader
            .read_next_frame()
            .unwrap()
            .expect("missing descriptor");
        assert_eq!(
            [f.left, f.top, f.width, f.height],
            bounds(&prev, &expected, 224, 224)
        );
        assert_eq!(f.dispose, gif::DisposalMethod::Keep);
        assert!(f.palette.is_none() && f.transparent.is_none());
        assert!(f.buffer.iter().all(|&x| usize::from(x) < pal.len()));
        if i > 0 {
            area += usize::from(f.width) * usize::from(f.height);
        }
        assert_eq!(display.next(), Some(if i == 22 { 200 } else { 8 }));
        assert_eq!(old.next(), Some(f.delay));
        assert_eq!(display.screen, expected);
        probes(art, 224, 224, &raw, &expected);
        for control in [&raw, &old.screen] {
            diff(&expected, control).close(raw.len() / 4);
        }
        prev = expected;
    }
    assert!(area < 22 * 224 * 224);
    assert_eq!(display.next(), None);
    assert_eq!(old.next(), None);
}

struct Case {
    name: String,
    arts: Vec<BoardArt>,
    w: u16,
    h: u16,
    clip: bool,
    start: usize,
}

impl Case {
    fn game(name: &str, data: &serde_json::Value, width: i32, height: i32) -> Self {
        // Freeze catalog cosmetics for both arms, without live_svg availability changes.
        Self {
            name: name.to_owned(),
            arts: boards(data, width, height),
            w: u16::try_from(width * 20 + 4).unwrap(),
            h: u16::try_from(height * 20 + 4).unwrap(),
            clip: false,
            start: 0,
        }
    }
    fn clip(&self) -> Self {
        let start = self.arts.len() - 26;
        Self {
            name: format!("{}-clip", self.name),
            arts: self.arts[start..].to_vec(),
            w: CLIP_SIDE,
            h: CLIP_SIDE,
            clip: true,
            start,
        }
    }
    fn timing(&self) -> (u16, u16) {
        if self.clip {
            (CLIP_FRAME_DELAY_CS, CLIP_FRAME_DELAY_CS)
        } else {
            (8, 200)
        }
    }
    fn encode(&self, new: bool) -> Vec<u8> {
        let timing = Some(self.timing());
        if !new {
            legacy_encode(&self.arts, self.w, self.h, timing)
        } else if self.clip {
            encode_clip_gif(&self.arts, CLIP_SIDE, CLIP_FRAME_DELAY_CS)
        } else {
            encode_gif(&self.arts, self.w, self.h, timing)
        }
        .unwrap()
    }

    fn measure(&self) -> String {
        let mut times = [vec![], vec![]];
        let mut sizes = [0; 2];
        for round in 0..=5 {
            for arm in [round % 2, 1 - round % 2] {
                let start = std::time::Instant::now();
                let bytes = self.encode(arm == 1);
                let seconds = start.elapsed().as_secs_f64();
                if round > 0 {
                    times[arm].push(seconds);
                }
                sizes[arm] = bytes.len();
            }
        }
        let [old, new] = times.map(|mut t| {
            t.sort_by(f64::total_cmp);
            t[2]
        });
        format!(
            "{} {}x{} frames={} legacy_s={old:.6} new_s={new:.6} time_ratio={:.4} legacy_bytes={} new_bytes={} byte_ratio={:.4}",
            self.name,
            self.w,
            self.h,
            self.arts.len(),
            new / old,
            sizes[0],
            sizes[1],
            sizes[1] as f64 / sizes[0] as f64
        )
    }

    fn comparison(&self, out: &Path, label: &str, screens: [&[u8]; 3]) {
        let mut pixels = vec![];
        let stride = usize::from(self.w) * 4;
        for y in 0..usize::from(self.h) {
            for screen in screens {
                pixels.extend_from_slice(&screen[y * stride..(y + 1) * stride]);
            }
        }
        let file = std::fs::File::create(out.join(format!("{}-{label}.png", self.name))).unwrap();
        let mut encoder = png::Encoder::new(file, u32::from(self.w) * 3, u32::from(self.h));
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&pixels)
            .unwrap();
    }

    fn parity(&self, out: &Path, csv: &mut std::fs::File) -> bool {
        let old = self.encode(false);
        let new = self.encode(true);
        let mut legacy = Display::new(&old);
        let mut display = Display::new(&new);
        for d in [&legacy, &display] {
            assert_eq!((d.reader.width(), d.reader.height()), (self.w, self.h));
            assert_eq!(d.reader.repeat(), gif::Repeat::Infinite);
        }
        let mut worst = None;
        let mut death = None;
        let mut hazard = false;
        for (i, art) in self.arts.iter().enumerate() {
            let turn = self.start + i;
            let (regular, last) = self.timing();
            let delay = if i + 1 == self.arts.len() {
                last
            } else {
                regular
            };
            assert_eq!(legacy.next(), Some(delay));
            assert_eq!(display.next(), Some(delay));
            let raw = frame_rgba(art, self.w, self.h).unwrap();
            probes(art, self.w, self.h, &raw, &display.screen);
            let errors = [
                diff(&display.screen, &legacy.screen),
                diff(&display.screen, &raw),
                diff(&legacy.screen, &raw),
            ];
            let pixels = raw.len() / 4;
            write!(csv, "{},{turn}", self.name).unwrap();
            for d in &errors {
                for k in 0..4 {
                    write!(csv, ",{},{:.8}", d.max[k], d.sum[k] as f64 / pixels as f64).unwrap();
                }
            }
            writeln!(csv).unwrap();
            errors[0].close(pixels);
            errors[1].close(pixels);
            let screens = [
                raw.as_slice(),
                legacy.screen.as_slice(),
                display.screen.as_slice(),
            ];
            let score = errors[0].score().max(errors[1].score());
            if worst.is_none_or(|(s, _)| score > s) {
                worst = Some((score, turn));
                self.comparison(out, "worst", screens);
            }
            if i == 0 {
                self.comparison(out, "first", screens);
            }
            if !hazard && !art.hazards.is_empty() {
                hazard = true;
                self.comparison(out, &format!("hazards-{turn}"), screens);
            }
            if death == turn.checked_sub(1) && turn > 0 {
                self.comparison(out, &format!("after-death-{turn}"), screens);
            }
            if i > 0
                && death.is_none()
                && (art.snakes.iter().any(|s| s.eliminated)
                    || art.snakes.len() < self.arts[i - 1].snakes.len())
            {
                death = Some(turn);
                self.comparison(out, &format!("death-{turn}"), screens);
            }
        }
        assert_eq!(legacy.next(), None);
        assert_eq!(display.next(), None);
        println!("{} worst turn {}", self.name, worst.unwrap().1);
        death.is_some()
    }
}

fn capture() -> Case {
    let game = fixture("engine-capture-addedb91/engine_game.json");
    assert_eq!(game["LastFrame"]["Turn"], 77);
    let case = Case::game(
        "addedb91",
        &fixture("engine-capture-addedb91/engine_frames_offset0_limit100.json"),
        11,
        11,
    );
    assert_eq!(case.arts.len(), 78);
    assert!(case.arts[0].snakes.iter().any(|s| s.body == [(1, 1); 3]));
    case
}

#[test]
fn still_and_clip() {
    let case = capture().clip();
    let single = &case.arts[..1];
    let raw = frame_rgba(&single[0], 504, 504).unwrap();
    assert!(
        raw.as_chunks::<4>()
            .0
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            > 256
    );
    for timing in [None, Some((0, 200))] {
        let bytes = encode_gif(single, 504, 504, timing).unwrap();
        let old = legacy_encode(single, 504, 504, timing).unwrap();
        assert_eq!(decode_gif(&bytes), decode_gif(&old));
        let mut d = Display::new(&bytes);
        assert_eq!(d.next(), Some(if timing.is_some() { 200 } else { 0 }));
        assert_eq!(
            d.reader.repeat(),
            if timing.is_some() {
                gif::Repeat::Infinite
            } else {
                gif::Repeat::Finite(0)
            }
        );
        assert_eq!(d.next(), None);
    }
    let bytes = case.encode(true);
    let mut d = Display::new(&bytes);
    for art in &case.arts {
        assert_eq!(d.next(), Some(20));
        let raw = frame_rgba(art, 504, 504).unwrap();
        diff(&d.screen, &raw).close(504 * 504);
        probes(art, 504, 504, &raw, &d.screen);
    }
    assert_eq!(d.next(), None);
}

#[test]
#[ignore = "release evidence with verified public replays"]
fn gif_export_bench() {
    let input = std::env::var("GIF_BENCH_DIR").unwrap();
    let output = std::env::var("GIF_BENCH_OUT").unwrap();
    let out = Path::new(&output);
    let mut cases = vec![];
    for entry in std::fs::read_dir(input).unwrap() {
        let path = entry.unwrap().path();
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let game = &data["Game"];
        assert_eq!(game["Status"], "complete");
        let id = game["ID"].as_str().unwrap();
        assert_eq!(path.file_stem().unwrap(), id);
        let dim = |k: &str| i32::try_from(game[k].as_i64().unwrap()).unwrap();
        cases.push(Case::game(id, &data, dim("Width"), dim("Height")));
    }
    cases.sort_by(|a, b| a.name.cmp(&b.name));
    let fetched = cases.len();
    assert!(fetched >= 4);
    for n in [2, 8] {
        assert!(cases.iter().any(|c| c.arts[0].snakes.len() == n));
    }
    assert!(cases.iter().any(|c| (225..=275).contains(&c.arts.len())));
    for sizes in [[7, 11], [19, 25]] {
        assert!(
            cases
                .iter()
                .any(|c| c.w == c.h && sizes.contains(&c.arts[0].width))
        );
    }
    let native = Case::game(
        "04e473b4",
        &fixture("exporter-native-04e473b4.json"),
        11,
        11,
    );
    assert_eq!(native.arts.len(), 23);
    let play = capture();
    cases.extend([native, play.clip(), play]);
    let mut summary = std::fs::File::create(out.join("summary.txt")).unwrap();
    writeln!(summary,"PNG columns show raw paint, legacy GIF, new GIF. Review full-board occupancy and cell colors together. Head and tail art can leave centers clear, so inspect their shapes directly.").unwrap();
    for case in &cases {
        let line = case.measure();
        println!("{line}");
        writeln!(summary, "{line}").unwrap();
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    writeln!(
        summary,
        "Pre-parity process peak {}",
        status.lines().find(|s| s.starts_with("VmHWM:")).unwrap()
    )
    .unwrap();
    let mut csv = std::fs::File::create(out.join("turns.csv")).unwrap();
    write!(csv, "game,turn").unwrap();
    for pair in ["new_legacy", "new_raw", "legacy_raw"] {
        for c in ["r", "g", "b", "a"] {
            write!(csv, ",{pair}_{c}_max,{pair}_{c}_mean").unwrap();
        }
    }
    writeln!(csv).unwrap();
    let mut death = false;
    for (i, c) in cases.iter().enumerate() {
        if c.parity(out, &mut csv) && i < fetched {
            death = true;
        }
    }
    assert!(death);
}

#[test]
fn small_snake_survives_overflow() {
    use crate::og::board::shape;
    use arena::design_kit::AssetKind;

    for (width, height) in [(11, 11), (19, 11)] {
        let art = BoardArt {
            width,
            height,
            ..Default::default()
        };
        assert_eq!(
            center(&art, 400, 300, (width / 2, height / 2)),
            Some(4 * (150 * 400 + 200))
        );
        assert_eq!(center(&art, 400, 300, (width, 0)), None);
        assert_eq!(center(&art, 400, 300, (-1, 0)), None);
    }
    let mut art = BoardArt {
        width: 25,
        height: 25,
        ..Default::default()
    };
    for (i, c) in [
        "#ff0044", "#00ff88", "#ee55cc", "#892fe1", "#e84911", "#66ffff", "#ddff00", "#1979ab",
    ]
    .iter()
    .enumerate()
    {
        let y = 22 - i32::try_from(i).unwrap() * 3;
        let len = if i == 7 { 3 } else { 21 };
        art.snakes.push(crate::og::board::BoardSnake {
            color: crate::og::canvas::snake_color(c),
            body: (0..len).map(|x| (23 - x, y)).collect(),
            // Layered cosmetics supply antialiased shades even on straight bodies.
            head: shape(AssetKind::Head, "pirate-special"),
            tail: shape(AssetKind::Tail, "pirate-special"),
            eliminated: false,
        });
    }
    let mut early = art.clone();
    early.snakes.pop();
    // All discovery paints are identical. Force overflow before the encoder
    // could scan beyond its sample and learn the short snake's fill on turn 13.
    let early_colors = frame_rgba(&early, 504, 504)
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| [p[0], p[1], p[2]])
        .collect::<std::collections::HashSet<_>>();
    assert!(
        early_colors.len() > 256,
        "expected palette overflow, got {} distinct RGBs",
        early_colors.len()
    );
    assert!(!early_colors.contains(&[25, 121, 171]));
    let mut arts = vec![early; 16];
    arts[13] = art;
    let fills = gif_encode::fills(&arts);
    assert_eq!(fills.len(), 8);
    gif_encode::COUNTS.set((0, 0));
    let bytes = encode_gif(&arts, 504, 504, Some((8, 200))).unwrap();
    assert_eq!(gif_encode::COUNTS.get(), (1, 1));
    let mut d = Display::new(&bytes);
    for c in fills {
        assert!(
            d.reader
                .global_palette()
                .unwrap()
                .as_chunks::<3>()
                .0
                .contains(&c)
        );
    }
    for (i, a) in arts.iter().enumerate() {
        assert!(d.next().is_some());
        let raw = frame_rgba(a, 504, 504).unwrap();
        let hits = probes(a, 504, 504, &raw, &d.screen);
        if i == 13 {
            assert!(hits[7] > 0);
            let k = center(a, 504, 504, a.snakes[7].body[1]).unwrap();
            assert_eq!(raw[k..k + 4], [25, 121, 171, 255]);
            assert_eq!(d.screen[k..k + 4], raw[k..k + 4]);
        }
    }
}
