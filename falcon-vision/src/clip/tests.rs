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

/// The corners of a `width` by `height` picture are the picture's and what is
/// added is the mean colour, which the model sees as 0.
fn assert_padded_and_never_cut(width: u32, height: u32) {
    let input = image_input(&RgbImage::from_pixel(width, height, Rgb([255; 3])));
    assert_eq!(input.shape(), [1, 3, 224, 224]);
    let white = (1.0 - MEAN[0]) / STD[0];
    assert!((input[[0, 0, 112, 112]] - white).abs() < 0.02);
    // Clear of the edge, which scaling blurs.
    let (long, short) = (width.max(height), width.min(height));
    let border = (long - short) as f32 / 2.0 * 224.0 / long as f32;
    if border > 8.0 {
        let at = if width < height {
            [0, 0, 112, 1]
        } else {
            [0, 0, 1, 112]
        };
        assert!(input[at].abs() < 0.02, "{}", input[at]);
    } else if border < 0.5 {
        assert!((input[[0, 0, 1, 1]] - white).abs() < 0.02);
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

/// Its padding is an odd number of pixels, so one side has one more.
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
