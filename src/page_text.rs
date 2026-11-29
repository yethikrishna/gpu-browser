/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;

use gpui::{Bounds, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window};
use servo::{CompositionEvent, CompositionState, ImeEvent, InputEvent};

use crate::Preview;

impl Preview {
    fn composition_event(&self, state: CompositionState, data: String) {
        self.input(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
            state,
            data,
        })));
    }

    pub(super) fn commit_page_text(&mut self, text: &str) {
        let marked = self.composition.take();
        if marked.is_none() {
            if text.is_empty() {
                return;
            }
            self.composition_event(CompositionState::Start, String::new());
        }
        // Servo inserts the text on Update. End only finalizes the composition.
        if marked.as_deref() != Some(text) {
            self.composition_event(CompositionState::Update, text.to_owned());
        }
        self.composition_event(CompositionState::End, text.to_owned());
    }

    pub(super) fn cancel_composition(&mut self) {
        if self.composition.is_some() {
            self.commit_page_text("");
        }
    }
}

impl EntityInputHandler for Preview {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let units: Vec<_> = self.composition.as_ref()?.encode_utf16().collect();
        let text = String::from_utf16(units.get(range.clone())?).ok()?;
        *actual = Some(range);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self
            .composition
            .as_ref()
            .map_or(0, |text| text.encode_utf16().count());
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.composition
            .as_ref()
            .map(|text| 0..text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        if let Some(text) = self.composition.clone() {
            self.commit_page_text(&text);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.commit_page_text(text);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.composition.replace(text.to_owned()).is_none() {
            self.composition_event(CompositionState::Start, String::new());
        }
        self.composition_event(CompositionState::Update, text.to_owned());
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Servo reports the focused field's rectangle; candidates go under it.
        self.ime.map(|(_, rect)| self.device_rect(rect))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
