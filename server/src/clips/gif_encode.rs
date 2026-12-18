//! One logical palette and a retained index screen for each animation.
use super::BoardArt;
use color_eyre::eyre::{Context as _, bail, eyre};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

type Rgb = [u8; 3];
type Paint<'a> = dyn FnMut(usize) -> cja::Result<Vec<u8>> + 'a;
type Bucket = Vec<(Rgb, u64)>;

#[cfg(test)]
thread_local! {
    pub(super) static COUNTS: std::cell::Cell<(usize,usize)>=const {std::cell::Cell::new((0,0))};
}

pub(super) fn fills(arts: &[BoardArt]) -> Vec<Rgb> {
    let mut colors = BTreeSet::new();
    for snake in arts.iter().flat_map(|a| &a.snakes) {
        let c = snake.color.to_color_u8();
        colors.insert([c.red(), c.green(), c.blue()]);
        if colors.len() == 16 {
            break;
        }
    }
    colors.into_iter().collect()
}

fn stats(bucket: &Bucket) -> (u8, u64, usize) {
    let mut lo = [255; 3];
    let mut hi = [0; 3];
    let mut pop = 0;
    for &(rgb, n) in bucket {
        pop += n;
        for k in 0..3 {
            lo[k] = lo[k].min(rgb[k]);
            hi[k] = hi[k].max(rgb[k]);
        }
    }
    let channel = (0..3).rev().max_by_key(|&k| hi[k] - lo[k]).unwrap();
    (hi[channel] - lo[channel], pop, channel)
}

fn quantize(hist: BTreeMap<Rgb, u64>, reserved: &[Rgb]) -> Vec<Rgb> {
    #[cfg(test)]
    COUNTS.set((COUNTS.get().0, COUNTS.get().1 + 1));
    let mut fixed: BTreeSet<_> = reserved.iter().copied().collect();
    let mut rest: Bucket = hist
        .into_iter()
        .filter(|(c, _)| !fixed.contains(c))
        .collect();
    rest.sort_unstable_by_key(|&(c, n)| (std::cmp::Reverse(n), c));
    fixed.extend(rest.drain(..16.min(rest.len())).map(|(c, _)| c));
    if rest.len() + fixed.len() <= 256 {
        fixed.extend(rest.into_iter().map(|(c, _)| c));
    } else {
        let mut boxes = vec![(stats(&rest), rest)];
        while boxes.len() + fixed.len() < 256 {
            let (priority, bucket) = boxes
                .iter_mut()
                .rev()
                .max_by_key(|((span, n, _), _)| (*span, *n))
                .unwrap();
            let (_, pop, k) = *priority;
            bucket.sort_unstable_by_key(|&(c, _)| (c[k], c));
            let mut sum = 0;
            let split = bucket
                .iter()
                .position(|&(_, n)| {
                    sum += n;
                    sum * 2 >= pop
                })
                .unwrap()
                + 1;
            let right = bucket.split_off(split.min(bucket.len() - 1));
            // Recompute only the two changed priorities.
            *priority = stats(bucket);
            boxes.push((stats(&right), right));
        }
        for ((_, n, _), bucket) in boxes {
            fixed.insert(std::array::from_fn(|k| {
                let sum: u64 = bucket.iter().map(|(c, w)| u64::from(c[k]) * w).sum();
                u8::try_from((sum + n / 2) / n).unwrap()
            }));
        }
    }
    fixed.into_iter().collect()
}

const SLOTS: usize = 8192;
pub(super) struct Palette {
    colors: Vec<Rgb>,
    cache: Vec<(u32, u8)>,
}
fn slot(key: u32) -> usize {
    (key.wrapping_mul(0x9e37_79b9) >> 19) as usize
}
fn key([r, g, b]: Rgb) -> u32 {
    u32::from_be_bytes([0, r, g, b])
}
fn rgb(p: &[u8]) -> Rgb {
    [p[0], p[1], p[2]]
}

fn checked(pixels: usize, rgba: Vec<u8>) -> cja::Result<Vec<u8>> {
    if pixels.checked_mul(4) != Some(rgba.len()) {
        bail!("Invalid GIF paint length");
    }
    Ok(rgba)
}

impl Palette {
    pub(crate) fn colors(&self) -> &[Rgb] {
        &self.colors
    }
    pub(crate) fn len(&self) -> usize {
        self.colors.len()
    }
    pub(super) fn build(
        count: usize,
        w: u16,
        h: u16,
        reserved: &[Rgb],
        paint: &mut Paint<'_>,
    ) -> cja::Result<Self> {
        #[cfg(test)]
        COUNTS.set((COUNTS.get().0 + 1, COUNTS.get().1));
        let pixels = usize::from(w) * usize::from(h);
        if count == 0 || pixels == 0 || reserved.len() > 16 {
            bail!("Invalid GIF inputs");
        }
        let mut sample = Vec::with_capacity(8);
        for i in [0, count / 2, count - 1]
            .into_iter()
            .chain([1, 2, 3, 5, 6, 7].map(|j| count.saturating_mul(j) / 8))
        {
            if !sample.contains(&i) && sample.len() < 8 {
                sample.push(i);
            }
        }
        let mut exact = BTreeSet::new();
        let mut hist = BTreeMap::new();
        for (order, i) in sample
            .iter()
            .copied()
            .chain((0..count).filter(|i| !sample.contains(i)))
            .enumerate()
        {
            if order >= sample.len() && exact.len() > 256 {
                break;
            }
            let rgba = checked(pixels, paint(i)?)?;
            if exact.len() <= 256 {
                let mut last = None;
                for p in rgba.as_chunks::<4>().0 {
                    let c = rgb(p);
                    if last == Some(c) {
                        continue;
                    }
                    last = Some(c);
                    if exact.insert(c) {
                        *hist.entry(c).or_default() += 1;
                        if exact.len() > 256 {
                            break;
                        }
                    }
                }
            }
            if order < sample.len() || exact.len() > 256 {
                let n = pixels.min(4096);
                for j in 0..n {
                    let pos = (j * pixels + i.wrapping_mul(997) % pixels) / n;
                    *hist.entry(rgb(&rgba[pos * 4..])).or_default() += 1;
                }
            }
        }
        let colors = if exact.len() > 256 {
            quantize(hist, reserved)
        } else {
            exact.into_iter().collect()
        };
        let mut cache = vec![(u32::MAX, 0); SLOTS];
        for (i, &c) in colors.iter().enumerate() {
            cache[slot(key(c))] = (key(c), u8::try_from(i)?);
        }
        Ok(Self { colors, cache })
    }

    fn index(&mut self, c: Rgb) -> u8 {
        let id = key(c);
        let entry = &mut self.cache[slot(id)];
        if entry.0 != id {
            let i = self.colors.binary_search(&c).unwrap_or_else(|_| {
                self.colors
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, p)| {
                        (0..3)
                            .map(|k| (i32::from(c[k]) - i32::from(p[k])).pow(2))
                            .sum::<i32>()
                    })
                    .unwrap()
                    .0
            });
            *entry = (id, u8::try_from(i).unwrap());
        }
        entry.1
    }
}

fn update(
    palette: &mut Palette,
    screen: &mut [u8],
    rgba: &[u8],
    width: u16,
    height: u16,
    first: bool,
) -> [u16; 4] {
    let (mut l, mut t, mut r, mut b) = (width, height, 0, 0);
    let mut last = ([0; 3], palette.index([0; 3]));
    for (y, row) in (0..height).zip(screen.chunks_exact_mut(usize::from(width))) {
        let start = usize::from(y) * usize::from(width) * 4;
        for ((x, old), p) in (0..width).zip(row).zip(rgba[start..].as_chunks::<4>().0) {
            let c = rgb(p);
            if c != last.0 {
                last = (c, palette.index(c));
            }
            if *old != last.1 {
                *old = last.1;
                l = l.min(x);
                t = t.min(y);
                r = r.max(x);
                b = b.max(y);
            }
        }
    }
    if first {
        [0, 0, width, height]
    } else if l == width {
        [0, 0, 1, 1]
    } else {
        [l, t, r - l + 1, b - t + 1]
    }
}

pub(crate) fn encode_with_paints(
    count: usize,
    width: u16,
    height: u16,
    timing: Option<(u16, u16)>,
    reserved: &[Rgb],
    paint: &mut Paint<'_>,
) -> cja::Result<Vec<u8>> {
    if count == 0 {
        bail!("Cannot encode a clip with no frames");
    }
    let stride = usize::from(width);
    let pixels = stride
        .checked_mul(usize::from(height))
        .ok_or_else(|| eyre!("GIF size overflow"))?;
    let mut palette = Palette::build(count, width, height, reserved, paint)?;
    let mut encoder = gif::Encoder::new(Vec::new(), width, height, palette.colors().as_flattened())
        .wrap_err("Failed to create clip GIF encoder")?;
    if timing.is_some() {
        encoder
            .set_repeat(gif::Repeat::Infinite)
            .wrap_err("Failed to set clip GIF repeat")?;
    }
    let mut screen = vec![0; pixels];
    for i in 0..count {
        let rgba = checked(pixels, paint(i)?)?;
        let [left, top, w, h] = update(&mut palette, &mut screen, &rgba, width, height, i == 0);
        drop(rgba);
        let buffer = if w == width && h == height {
            Cow::Borrowed(screen.as_slice())
        } else {
            let mut crop = Vec::with_capacity(usize::from(w) * usize::from(h));
            for y in top..top + h {
                let start = usize::from(y) * stride + usize::from(left);
                crop.extend_from_slice(&screen[start..start + usize::from(w)]);
            }
            Cow::Owned(crop)
        };
        let frame = gif::Frame {
            left,
            top,
            width: w,
            height: h,
            buffer,
            dispose: gif::DisposalMethod::Keep,
            delay: timing.map_or(
                0,
                |(regular, last)| if i + 1 == count { last } else { regular },
            ),
            ..Default::default()
        };
        encoder
            .write_frame(&frame)
            .wrap_err("Failed to write clip GIF frame")?;
    }
    Ok(encoder.into_inner()?)
}

#[cfg(test)]
mod tests {
    use super::super::gif_checks::decode_gif;
    use super::*;

    fn ramp(n: u16) -> Vec<u8> {
        (0..n)
            .flat_map(|i| {
                let [a, b] = i.to_be_bytes();
                [a, b, 71, 255]
            })
            .collect()
    }

    #[test]
    fn palette_boundaries() {
        for n in [1, 3, 256, 257] {
            let raw = ramp(n);
            let run = || {
                COUNTS.set((0, 0));
                let bytes =
                    encode_with_paints(2, n, 1, None, &[[250, 1, 2]], &mut |_| Ok(raw.clone()))
                        .unwrap();
                assert_eq!(COUNTS.get(), (1, usize::from(n > 256)));
                bytes
            };
            let bytes = run();
            assert_eq!(bytes, run());
            let reader = gif::DecodeOptions::new()
                .read_info(bytes.as_slice())
                .unwrap();
            let table = reader.global_palette().unwrap();
            if n <= 256 {
                let expected: Vec<_> = raw.as_chunks::<4>().0.iter().flat_map(|p| rgb(p)).collect();
                assert!(table.starts_with(&expected));
                assert!(table[expected.len()..].iter().all(|&c| c == 0));
                assert_eq!(decode_gif(&bytes).2, vec![(0, raw.clone()), (0, raw)]);
            } else {
                assert!(table.as_chunks::<3>().0.contains(&[250, 1, 2]));
            }
        }
    }

    #[test]
    fn immediate_overflow_limits_discovery_to_eight_paints() {
        let raw = ramp(257);
        for count in [8, 9, 250] {
            let mut calls = vec![0usize; count];
            encode_with_paints(count, 257, 1, None, &[], &mut |i| {
                calls[i] += 1;
                Ok(raw.clone())
            })
            .unwrap();
            // Every turn is written once, and eight distinct turns train the palette.
            assert_eq!(calls.iter().sum::<usize>(), count + 8);
            assert!(calls.iter().all(|&n| n == 1 || n == 2));
        }
    }

    #[test]
    fn late_overflow_and_errors() {
        COUNTS.set((0, 0));
        let mut calls = [0; 16];
        let bytes = encode_with_paints(16, 257, 1, None, &[], &mut |i| {
            calls[i] += 1;
            let mut raw = ramp(257);
            if i != 13 {
                raw[1024] = 0;
            }
            Ok(raw)
        })
        .unwrap();
        assert_eq!(COUNTS.get(), (1, 1));
        assert_eq!(calls[13], 2);
        assert_eq!(calls[14], 1);
        assert_eq!(calls[15], 2);
        assert_eq!(decode_gif(&bytes).2.len(), 16);
        for (n, w, h) in [(0, 1, 1), (2, 0, 1), (2, 1, 0), (2, 2, 2)] {
            assert!(encode_with_paints(n, w, h, None, &[], &mut |_| Ok(vec![])).is_err());
        }
        let mut calls = 0;
        assert!(
            encode_with_paints(2, 1, 1, None, &[], &mut |_| {
                calls += 1;
                if calls == 3 {
                    bail!("paint failure");
                }
                Ok(ramp(1))
            })
            .is_err()
        );
        assert_eq!(calls, 3);
    }

    #[test]
    fn cache_collisions() {
        let a = [0, 0, 0];
        let b = (1u32..=0x00ff_ffff)
            .find(|&i| slot(i) == slot(0))
            .unwrap()
            .to_be_bytes();
        let raw = [0, 0, 0, 255, b[1], b[2], b[3], 255].repeat(3);
        let bytes = encode_with_paints(2, 1, 6, None, &[], &mut |_| Ok(raw.clone())).unwrap();
        assert_eq!(decode_gif(&bytes).2[1].1, raw);
        let mut p =
            Palette::build(2, 2, 1, &[], &mut |_| Ok(vec![0, 0, 0, 255, 2, 0, 0, 255])).unwrap();
        assert_eq!(p.colors()[0], a);
        assert_eq!(p.index([1, 0, 0]), 0);
    }

    #[test]
    fn minimal_replacements() {
        let screens = [
            [1, 0, 0, 0, 0, 0],
            [1, 0, 0, 0, 0, 0],
            [1, 0, 0, 0, 0, 1],
            [0, 0, 0, 0, 0, 0],
            [1, 1, 1, 1, 1, 1],
        ];
        let paint = |i: usize| {
            screens[i]
                .iter()
                .flat_map(|&v| [v, 0, 0, 255])
                .collect::<Vec<u8>>()
        };
        let bytes = encode_with_paints(5, 3, 2, Some((0, 77)), &[], &mut |i| Ok(paint(i))).unwrap();
        let mut reader = gif::DecodeOptions::new()
            .read_info(bytes.as_slice())
            .unwrap();
        let frames = decode_gif(&bytes).2;
        assert_eq!(frames.len(), 5);
        for (i, rect) in [
            [0, 0, 3, 2],
            [0, 0, 1, 1],
            [2, 1, 1, 1],
            [0, 0, 3, 2],
            [0, 0, 3, 2],
        ]
        .iter()
        .enumerate()
        {
            let f = reader
                .read_next_frame()
                .unwrap()
                .expect("missing descriptor");
            assert_eq!([f.left, f.top, f.width, f.height], *rect);
            assert_eq!(frames[i], (if i == 4 { 77 } else { 0 }, paint(i)));
        }
        assert_eq!(reader.repeat(), gif::Repeat::Infinite);
    }
}
