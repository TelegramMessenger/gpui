use std::{borrow::Cow, iter, ops::Range};

use accesskit::{Node, Role, TextDirection};
use itertools::Either;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    A11ySubtreeBuilder, Bounds, Pixels, WrapAffinity, WritingDirection, element::a11y_device_rect,
    point, size,
};

use super::{TextLayout, TextPlacement};

const MAX_CHARACTER_BYTES: usize = u8::MAX as usize;
const MAX_RUN_CHARACTERS: usize = u8::MAX as usize + 1;

struct Character {
    bytes: Range<usize>,
    bounds: Bounds<Pixels>,
    direction: TextDirection,
    starts_word: bool,
}

impl TextLayout {
    pub(super) fn add_accessible_text(&self, scale: f32, subtree: &mut A11ySubtreeBuilder<'_>) {
        let state = self.0.borrow();
        let Some(state) = state.as_ref() else { return };
        let Some(TextPlacement { bounds, align }) = state.placement else {
            return;
        };

        let mut line_origin = bounds.origin;
        let mut run_index = 0;
        let mut characters = Vec::new();
        for (line_index, line) in state.lines.iter().enumerate() {
            let first_row_origin = line_origin;
            let placed = line
                .placed(state.line_height, align, bounds.size.width)
                .at(first_row_origin);
            line_origin.y += line.size(state.line_height).height;

            let text = if line_index + 1 < state.lines.len() {
                let mut text = line.text.to_string();
                text.push('\n');
                Cow::Owned(text)
            } else {
                Cow::Borrowed(line.text.as_ref())
            };
            let mut word_starts = text
                .unicode_word_indices()
                .map(|(index, _)| index)
                .peekable();
            let mut clusters = placed.accessibility_clusters().into_iter().peekable();
            let mut previous = None;
            characters.clear();
            for bytes in character_ranges(&text) {
                let mut starts_word = false;
                while word_starts.next_if(|index| *index < bytes.end).is_some() {
                    starts_word = true;
                }

                let first = clusters.next_if(|cluster| cluster.index < bytes.end);
                let direction_cluster = first
                    .filter(|cluster| cluster.index == bytes.start)
                    .or(previous)
                    .or(first)
                    .or_else(|| clusters.peek().copied());
                let direction = match direction_cluster {
                    Some(cluster) if cluster.direction == WritingDirection::RightToLeft => {
                        TextDirection::RightToLeft
                    }
                    _ => TextDirection::LeftToRight,
                };
                let bounds = if let Some(first) = first {
                    let mut bounds = first.bounds;
                    previous = Some(first);
                    while let Some(cluster) = clusters.next_if(|cluster| cluster.index < bytes.end)
                    {
                        bounds = bounds.union(&cluster.bounds);
                        previous = Some(cluster);
                    }
                    bounds
                } else if bytes.end > line.len()
                    && let Some(caret) = placed.caret_bounds(line.len(), WrapAffinity::Upstream)
                {
                    // The appended hard break uses the existing trailing caret for this line.
                    caret
                } else {
                    // A character without its own glyph has a caret edge on
                    // its neighboring cluster, but no width of its own.
                    let origin = if let Some(cluster) = previous {
                        let x = match cluster.direction {
                            WritingDirection::RightToLeft => cluster.bounds.left(),
                            WritingDirection::LeftToRight => cluster.bounds.right(),
                        };
                        point(x, cluster.bounds.top())
                    } else if let Some(cluster) = clusters.peek() {
                        let x = match cluster.direction {
                            WritingDirection::RightToLeft => cluster.bounds.right(),
                            WritingDirection::LeftToRight => cluster.bounds.left(),
                        };
                        point(x, cluster.bounds.top())
                    } else {
                        first_row_origin
                    };
                    Bounds::new(origin, size(Pixels::ZERO, state.line_height))
                };
                characters.push(Character {
                    bytes,
                    bounds,
                    direction,
                    starts_word,
                });
            }

            // Link runs in reading order within each visual row so AccessKit can read
            // the complete line across direction changes and character count limits.
            for row in characters.chunk_by(|a, b| a.bounds.top() == b.bounds.top()) {
                let mut runs = row
                    .chunk_by(|a, b| a.direction == b.direction)
                    .flat_map(|group| group.chunks(MAX_RUN_CHARACTERS))
                    .peekable();
                let mut previous = None;
                while let Some(run) = runs.next() {
                    let id = subtree.synthetic_node_id(run_index);
                    let mut node = text_run_node(run, &text, scale);
                    if let Some(previous) = previous {
                        node.set_previous_on_line(previous);
                    }
                    run_index += 1;
                    if runs.peek().is_some() {
                        node.set_next_on_line(subtree.synthetic_node_id(run_index));
                    }
                    subtree.push_child(id, node);
                    previous = Some(id);
                }
            }
        }
    }
}

fn character_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    text.grapheme_indices(true).flat_map(|(start, grapheme)| {
        if grapheme.len() > MAX_CHARACTER_BYTES {
            // AccessKit stores each selectable character's UTF-8 length in a u8.
            Either::Left(grapheme.char_indices().map(move |(offset, ch)| {
                let start = start + offset;
                start..start + ch.len_utf8()
            }))
        } else {
            Either::Right(iter::once(start..start + grapheme.len()))
        }
    })
}

fn text_run_node(characters: &[Character], text: &str, scale: f32) -> Node {
    let first = &characters[0];
    let bounds = characters
        .iter()
        .skip(1)
        .fold(first.bounds, |bounds, ch| bounds.union(&ch.bounds));
    let rect = a11y_device_rect(bounds, scale);
    let mut lengths = Vec::with_capacity(characters.len());
    let mut positions = Vec::with_capacity(characters.len());
    let mut widths = Vec::with_capacity(characters.len());
    let mut word_starts = Vec::new();
    for (i, ch) in characters.iter().enumerate() {
        let character_rect = a11y_device_rect(ch.bounds, scale);
        let position = match first.direction {
            TextDirection::RightToLeft => rect.x1 - character_rect.x1,
            _ => character_rect.x0 - rect.x0,
        };
        lengths.push(ch.bytes.len() as u8);
        positions.push(position as f32);
        widths.push(character_rect.width() as f32);
        if ch.starts_word {
            word_starts.push(i as u8);
        }
    }

    let end = characters.last().unwrap().bytes.end;
    let mut node = Node::new(Role::TextRun);
    node.set_value(&text[first.bytes.start..end]);
    node.set_bounds(rect);
    node.set_text_direction(first.direction);
    node.set_character_lengths(lengths);
    node.set_character_positions(positions);
    node.set_character_widths(widths);
    node.set_word_starts(word_starts);
    node
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Context, InteractiveElement, IntoElement, ParentElement, Render,
        StatefulInteractiveElement, Styled, TestAppContext, Window, div, point, px, text,
    };

    const SAMPLE: &str = "Aé e\u{301} 日本\n\nSecond line";

    struct StaticTextView;

    struct LineBoundariesView;

    impl Render for LineBoundariesView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .text_size(px(2.))
                .child(text!(format!("{}\nFinal row", "a".repeat(260))))
        }
    }

    impl Render for StaticTextView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(
                    div()
                        .id("heading")
                        .role(Role::Heading)
                        .ml(px(12.))
                        .child(text!(SAMPLE)),
                )
                .child(
                    div()
                        .id("password")
                        .role(Role::PasswordInput)
                        .child(text!("masked")),
                )
                .child(div().id("spin").role(Role::SpinButton).child(text!("123")))
                .child(
                    div()
                        .id("explicit-label")
                        .role(Role::Label)
                        .child(text!("nested label")),
                )
        }
    }

    #[test]
    fn static_accessibility_text_preserves_character_byte_boundaries() {
        let text = "Aé e\u{301}👩‍💻\r\n日本";
        let characters = character_ranges(text)
            .map(|range| &text[range])
            .collect::<Vec<_>>();
        assert_eq!(
            characters,
            ["A", "é", " ", "e\u{301}", "👩‍💻", "\r\n", "日", "本"]
        );

        let long_grapheme = format!("a{}", "\u{301}".repeat(130));
        let ranges = character_ranges(&long_grapheme).collect::<Vec<_>>();
        assert!(
            ranges
                .iter()
                .all(|range| range.len() <= MAX_CHARACTER_BYTES)
        );
        assert_eq!(
            ranges
                .into_iter()
                .map(|range| &long_grapheme[range])
                .collect::<String>(),
            long_grapheme
        );
    }

    #[test]
    fn static_accessibility_text_rounds_shared_character_edges_in_both_directions() {
        let character = |bytes, left, right, direction| Character {
            bytes,
            bounds: Bounds::from_corners(point(px(left), px(1.4)), point(px(right), px(16.6))),
            direction,
            starts_word: false,
        };
        let ltr = TextDirection::LeftToRight;
        let rtl = TextDirection::RightToLeft;
        let runs = [
            (
                "éx",
                [
                    character(0..2, 2.4, 5.2, ltr),
                    character(2..3, 5.2, 11.1, ltr),
                ],
                [2, 1],
                [4., 8.],
            ),
            (
                "אב",
                [
                    character(0..2, 5.2, 11.1, rtl),
                    character(2..4, 2.4, 5.2, rtl),
                ],
                [2, 2],
                [8., 4.],
            ),
        ];
        for (text, characters, lengths, widths) in runs {
            let node = text_run_node(&characters, text, 1.37);
            let bounds = node.bounds().unwrap();
            assert_eq!((bounds.x0, bounds.x1), (3., 15.));
            assert_eq!((bounds.y0, bounds.y1), (2., 23.));
            assert_eq!(node.value(), Some(text));
            assert_eq!(node.character_lengths(), lengths);
            assert_eq!(node.character_positions(), Some([0., widths[0]].as_slice()));
            assert_eq!(node.character_widths(), Some(widths.as_slice()));
        }
    }

    #[crate::test]
    fn static_accessibility_text_links_only_runs_on_the_same_row(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| LineBoundariesView);
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            let update = window.last_a11y_tree_update().unwrap();
            let (_, label) = update
                .nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Label)
                .unwrap();
            let runs = label
                .children()
                .iter()
                .map(|id| {
                    update
                        .nodes
                        .iter()
                        .find(|(node_id, _)| id == node_id)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            let [(first_id, first), (second_id, second), (_, final_row)] = runs[..] else {
                panic!("expected two runs on the first row and one on the second");
            };
            assert_eq!(first.character_lengths().len(), MAX_RUN_CHARACTERS);
            assert_eq!(second.value(), Some("aaaa\n"));
            assert_eq!(final_row.value(), Some("Final row"));
            assert_eq!(first.bounds().unwrap().y0, second.bounds().unwrap().y0);
            assert!(second.bounds().unwrap().y0 < final_row.bounds().unwrap().y0);
            assert_eq!(first.previous_on_line(), None);
            assert_eq!(first.next_on_line(), Some(*second_id));
            assert_eq!(second.previous_on_line(), Some(*first_id));
            assert_eq!(second.next_on_line(), None);
            assert_eq!(final_row.previous_on_line(), None);
            assert_eq!(final_row.next_on_line(), None);
        });
    }

    #[crate::test]
    fn static_accessibility_text_adds_runs_to_the_existing_label(cx: &mut TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| StaticTextView);
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            assert!(!window.a11y.is_active());
            assert!(window.last_a11y_tree_update().is_none());
        });

        cx.simulate_scale_factor_change(1.37);
        cx.simulate_accessibility_activation();
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            let update = window.last_a11y_tree_update().unwrap();
            let get = |id| {
                &update
                    .nodes
                    .iter()
                    .find(|(node_id, _)| *node_id == id)
                    .unwrap()
                    .1
            };

            let heading = update
                .nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Heading)
                .unwrap();
            assert_eq!(heading.1.children().len(), 1);
            let label = get(heading.1.children()[0]);
            assert_eq!(label.role(), Role::Label);
            assert_eq!(label.value(), Some(SAMPLE));
            let runs = label
                .children()
                .iter()
                .map(|id| get(*id))
                .collect::<Vec<_>>();
            assert_eq!(
                runs.iter()
                    .map(|node| node.value().unwrap())
                    .collect::<String>(),
                SAMPLE
            );
            assert!(runs.iter().all(|node| node.role() == Role::TextRun));
            assert!(runs.iter().all(|node| {
                node.character_positions()
                    .unwrap()
                    .iter()
                    .chain(node.character_widths().unwrap())
                    .all(|value| value.fract() == 0.)
            }));
            assert!(runs[0].bounds().unwrap().height() > 0.);
            assert!(runs[0].bounds().unwrap().x0 >= 12.);
            assert!(runs.last().unwrap().bounds().unwrap().y0 > runs[0].bounds().unwrap().y0);
            assert!(
                runs.iter()
                    .any(|node| node.character_lengths().contains(&3))
            );

            let password = update
                .nodes
                .iter()
                .find(|(_, node)| node.role() == Role::PasswordInput)
                .unwrap();
            assert!(get(password.1.children()[0]).children().is_empty());
            let run_count = update
                .nodes
                .iter()
                .filter(|(_, node)| node.role() == Role::TextRun)
                .count();
            assert_eq!(run_count, runs.len());
        });
    }
}
