use proptest::prelude::*;
use serde_json::Value;

use super::*;

/// The reference: see `clip_reference.py` beside it.
fn reference() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/clip_reference.json")).unwrap()
}

/// The part of the real vocabulary the reference texts can use, in order,
/// and what each token of it stands for.
fn tokenizer() -> (ClipTokenizer, Vec<String>) {
    let reference = reference();
    let merges: Vec<&str> = reference["merges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    let mut shown: Vec<String> = alphabet().map(|(_, c)| c.to_string()).collect();
    shown.extend(alphabet().map(|(_, c)| format!("{c}{WORD_END}")));
    shown.extend(merges.iter().map(|m| m.replacen(' ', "", 1)));
    let vocabulary = format!("#version: 0.2\n{}\n", merges.join("\n"));
    (ClipTokenizer::parse(&vocabulary).unwrap(), shown)
}

/// The tokens between the markers, as what they stand for.
fn pieces(tokenizer: &ClipTokenizer, shown: &[String], text: &str) -> Vec<String> {
    let tokens = tokenizer.encode(text);
    let (start, end) = (shown.len() as i64, shown.len() as i64 + 1);
    assert_eq!(tokens.first(), Some(&start));
    assert_eq!(tokens.last(), Some(&end));
    tokens[1..tokens.len() - 1]
        .iter()
        .map(|t| shown[usize::try_from(*t).unwrap()].clone())
        .collect()
}

/// Every text splits into the pieces CLIP's own tokenizer makes of it. That
/// their ids are the same too is `tests/ort_clip.rs`'s to show, with the
/// whole vocabulary.
#[test]
fn text_splits_as_the_reference_does() {
    let (tokenizer, shown) = tokenizer();
    for text in reference()["texts"].as_array().unwrap() {
        let said = text["text"].as_str().unwrap();
        let mut expected: Vec<&str> = text["pieces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        expected.truncate(MAX_TOKENS - 2);
        assert_eq!(pieces(&tokenizer, &shown, said), expected, "{said}");
    }
}

/// The bytes a token's shown form stands for.
fn spelled(piece: &str) -> Vec<u8> {
    piece
        .trim_end_matches(WORD_END)
        .chars()
        .map(|c| alphabet().find(|(_, shown)| *shown == c).unwrap().0)
        .collect()
}

/// How far Catmull-Rom reads, in source pixels, or in output pixels where it
/// shrinks: past it the filter's weight is 0.
const REACH: f64 = 2.0;

/// A `width` by `height` picture reaches the model whole, in the middle, with
/// the mean colour, which the model sees as 0, on both sides of its shorter
/// dimension.
///
/// An output row reads the source rows within the filter's reach of its
/// centre. One that reads only padding is exactly the mean colour and one
/// that reads only the picture is exactly the picture's; one that reads both
/// is blurred, and not checked. Columns are the same.
fn assert_padded_and_never_cut(width: u32, height: u32) {
    let side = width.max(height);
    let short = width.min(height);
    let before = (side - short) / 2;
    let picture = before..before + short;
    let ratio = f64::from(side) / f64::from(SIDE);
    let centre = |at: u32| (f64::from(at) + 0.5) * ratio - 0.5;
    let reach = REACH * ratio.max(1.0);
    // Whether an output row reads the picture, and whether it reads padding.
    let reads: Vec<(bool, bool)> = (0..SIDE)
        .map(|at| {
            let read = |i: &u32| (f64::from(*i) - centre(at)).abs() < reach;
            let (shown, added): (Vec<u32>, Vec<u32>) =
                (0..side).filter(read).partition(|i| picture.contains(i));
            (!shown.is_empty(), !added.is_empty())
        })
        .collect();
    // The last output row reads fewer than the last 4 source rows: half a row
    // and the filter's reach come to 2.5 * 399 / 224 - 0.5 = 3.95. The wider
    // side has those 4 from a difference of 7 on. Below that some sizes, and
    // below 3 all of them, have no row clear of the picture.
    if side - short >= 7 {
        assert!(reads.contains(&(false, true)), "no padding is checked");
    }

    let input = image_input(&RgbImage::from_pixel(width, height, Rgb([255; 3])));
    assert_eq!(input.shape(), [1, 3, 224, 224]);
    for ((_, channel, y, x), value) in input.indexed_iter() {
        let expected = match reads[if width < height { x } else { y }] {
            (true, false) => (1.0 - MEAN[channel]) / STD[channel],
            (false, true) => 0.0,
            _ => continue,
        };
        // MEAN_COLOUR is the mean to the nearest of 255 levels.
        let rounding = 0.51 / 255.0 / STD[channel];
        assert!(
            (value - expected).abs() < rounding,
            "{width}x{height}: {value} at channel {channel}, row {y}, column {x}, not {expected}"
        );
    }

    // The outermost pixels, white around the mean colour, show on every side.
    let framed = image_input(&RgbImage::from_fn(width, height, |x, y| {
        if x == 0 || y == 0 || x == width - 1 || y == height - 1 {
            Rgb([255; 3])
        } else {
            MEAN_COLOUR
        }
    }));
    let nearest = |source: u32| {
        let distance = |at: &u32| (centre(*at) - f64::from(source)).abs();
        (0..SIDE)
            .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            .unwrap() as usize
    };
    let edges = |length: u32| {
        let first = (side - length) / 2;
        [nearest(first), nearest(first + length - 1)]
    };
    let [left, right] = edges(width);
    let [top, bottom] = edges(height);
    for (y, x) in [(112, left), (112, right), (top, 112), (bottom, 112)] {
        // The nearest row is half an output row off at most, where the filter
        // weighs 0.56, spread over up to 399 / 224 rows: 0.31 of white's 1.93.
        assert!(
            framed[[0, 0, y, x]] > 0.5,
            "{width}x{height}: the picture's edge is cut at row {y}, column {x}"
        );
    }
}

proptest! {
    /// Whatever is typed, the tokens spell it: all of it but white space
    /// and case, in order, as far as the model reads.
    #[test]
    fn tokens_spell_the_text(text in "\\PC{0,40}|[a-z' 0-9]{0,60}|([a-z]{1,9} ){0,60}") {
        let (tokenizer, shown) = tokenizer();
        let pieces = pieces(&tokenizer, &shown, &text);
        prop_assert!(pieces.len() <= MAX_TOKENS - 2);
        let spelt: Vec<u8> = pieces.iter().flat_map(|p| spelled(p)).collect();
        let kept: String = text.to_lowercase().split_whitespace().collect();
        if pieces.len() < MAX_TOKENS - 2 {
            prop_assert_eq!(spelt, kept.as_bytes());
        } else {
            prop_assert!(kept.as_bytes().starts_with(&spelt));
        }
    }

    /// A picture of any shape is shown whole.
    #[test]
    fn a_picture_is_padded_and_never_cut(width in 32u32..400, height in 32u32..400) {
        assert_padded_and_never_cut(width, height);
    }
}

/// Three rows are added, one above and two below, too few above for any output
/// row to be clear of the picture.
#[test]
fn a_picture_padded_unevenly_is_never_cut() {
    assert_padded_and_never_cut(41, 38);
}

#[test]
fn a_vocabulary_that_is_none_is_refused() {
    for (vocabulary, line) in [
        ("#version: 0.2\na b\nab q r\n", "ab q r"),
        ("#version: 0.2\nabc d\n", "abc d"),
        ("header\n\u{8}\u{3}\n", "\u{8}\u{3}"),
    ] {
        let error = ClipTokenizer::parse(vocabulary).unwrap_err();
        assert!(error.contains(line), "{error}");
    }
}

#[test]
fn an_embedding_is_scaled_to_length_one() {
    assert_eq!(unit(vec![3.0, 0.0, -4.0]), [0.6, 0.0, -0.8]);
    assert_eq!(unit(vec![0.0, 0.0]), [0.0, 0.0]);
}
