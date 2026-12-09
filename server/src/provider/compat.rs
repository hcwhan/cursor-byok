//! Removes leaked control markers only from OpenAI-compatible providers' visible text.
use futures_util::{Stream, StreamExt};

use super::{ModelEvent, ProviderStream};
use crate::Result;

const MAX_MARKER_BYTES: usize = 4096;
const DSML_OPEN: &str = "<｜DSML｜";
const DSML_CLOSE: &str = "</｜DSML｜";

#[derive(Default)]
struct Markers {
    pending: String,
}

/// A lone '<' or a split DSML closing tag also needs the next delta to disambiguate it.
fn could_be_marker(s: &str) -> bool {
    s.starts_with("<｜") || DSML_CLOSE.starts_with(s) || s.starts_with(DSML_CLOSE)
}

impl Markers {
    fn push(&mut self, text: String) -> Option<String> {
        if self.pending.is_empty()
            && !text
                .match_indices('<')
                .any(|(i, _)| could_be_marker(&text[i..]))
        {
            return Some(text);
        }
        let mut visible = String::new();
        for ch in text.chars() {
            if ch == '<' || self.pending.len() + ch.len_utf8() > MAX_MARKER_BYTES {
                visible.push_str(&self.pending);
                self.pending.clear();
            }
            if ch != '<' && self.pending.is_empty() {
                visible.push(ch);
                continue;
            }
            self.pending.push(ch);
            if ch == '>'
                && ((self.pending.starts_with("<｜") && self.pending.ends_with("｜>"))
                    || self.pending.starts_with(DSML_OPEN)
                    || self.pending.starts_with(DSML_CLOSE))
            {
                self.pending.clear();
            } else if !could_be_marker(&self.pending) {
                visible.push_str(&self.pending);
                self.pending.clear();
            }
        }
        (!visible.is_empty()).then_some(visible)
    }
}

/// Run after Responses reconciles raw deltas with its cumulative snapshots. Tool
/// JSON, reasoning, replay state and the recorder's wire bytes are not prose.
pub(super) fn filter_text(
    events: impl Stream<Item = Result<ModelEvent>> + Send + 'static,
) -> ProviderStream {
    Box::pin(async_stream::stream! {
        futures_util::pin_mut!(events);
        let mut markers = Markers::default();
        while let Some(event) = events.next().await {
            match event {
                Ok(ModelEvent::TextDelta(text)) => {
                    if let Some(text) = markers.push(text) {
                        yield Ok(ModelEvent::TextDelta(text));
                    }
                }
                other => {
                    if matches!(other, Ok(ModelEvent::TextEnd) | Err(_)) && !markers.pending.is_empty() {
                        yield Ok(ModelEvent::TextDelta(std::mem::take(&mut markers.pending)));
                    }
                    yield other;
                }
            }
        }
        if !markers.pending.is_empty() {
            yield Ok(ModelEvent::TextDelta(markers.pending));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::TryStreamExt;

    #[test]
    fn prose_and_html_keep_the_original_string_allocation() {
        let text = "text 1 < 2 and <section>input</section>".to_owned();
        let original = text.as_ptr();
        let passed = Markers::default().push(text).unwrap();
        assert_eq!(passed.as_ptr(), original);
    }

    #[tokio::test]
    async fn every_character_boundary_keeps_literals_and_removes_complete_markers() {
        let source = "前<｜a>b｜><｜DSML｜invoke></｜DSML｜invoke></｜><html> 1 < 2<｜尾";
        let chunks = source
            .chars()
            .map(|ch| Ok(ModelEvent::TextDelta(ch.to_string())))
            .collect::<Vec<_>>();
        let events: Vec<_> = filter_text(futures_util::stream::iter(chunks))
            .try_collect()
            .await
            .unwrap();
        let text: String = events
            .into_iter()
            .map(|event| match event {
                ModelEvent::TextDelta(delta) => delta,
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(text, "前</｜><html> 1 < 2<｜尾");
    }
}
