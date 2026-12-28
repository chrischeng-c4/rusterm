//! A text that is measured once for each width.
//!
//! The layout asks for the size of a text again for each level of the columns
//! and rows around it, which in the panel was some hundred times for one text
//! and about 100 ms for one layout. A measured group of one text is asked as
//! often, and keeps what it has found.

use std::sync::Mutex;

use surface::{MeasuredGroupLayout, Node, Rect, Role, Style, TextMeasurer};
use surface_app::View;

use crate::view::V;

/// The fonts and the width that were asked for.
type Asked = (usize, Option<u32>);

#[derive(Debug, Default)]
struct Once {
    found: Mutex<Vec<(Asked, (f32, f32))>>,
}

impl MeasuredGroupLayout for Once {
    fn measure(
        &self,
        children: &[&Node],
        width: Option<f32>,
        fonts: &mut dyn TextMeasurer,
    ) -> (f32, f32) {
        let Some((text, spans)) = children
            .first()
            .and_then(|node| Some((node, node.spans()?)))
        else {
            return (0., 0.);
        };
        let by = std::ptr::from_mut(fonts).cast::<u8>() as usize;
        let key = (by, width.map(f32::to_bits));
        let mut found = self
            .found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, size)) = found.iter().find(|(asked, _)| *asked == key) {
            return *size;
        }
        let size = fonts.measure_spans(spans, &text.style().text_style(), width);
        found.push((key, size));
        size
    }

    fn place(&self, children: &[&Node], size: (f32, f32), _: &mut dyn TextMeasurer) -> Vec<Rect> {
        children
            .iter()
            .map(|_| Rect::new(0., 0., size.0, size.1))
            .collect()
    }
}

/// The text node `text`, which has spans, in such a group.
pub(super) fn once(text: Node) -> V {
    let group = Node::new(Role::Group, "")
        .measured_group(Once::default())
        .shrink_to_fit_width();
    View::new(group).children([View::new(text)])
}

/// The same, which keeps its one line: a row with little room does not make it
/// narrower.
pub(super) fn whole(text: Node) -> V {
    let group = Node::new(Role::Group, "")
        .measured_group(Once::default())
        .styled(Style::default().shrink(0.));
    View::new(group).children([View::new(text)])
}
