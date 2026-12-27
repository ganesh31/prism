//! The symbol each link colour shows, for every window.

use std::collections::HashMap;

use gpui_kit::{App, BorrowAppContext as _, Global};
use prism_core::InstrumentKey;

use crate::kind::LinkColour;

#[derive(Default)]
pub struct Links(HashMap<LinkColour, InstrumentKey>);

impl Global for Links {}

impl Links {
    pub fn symbol(&self, colour: LinkColour) -> Option<&InstrumentKey> {
        self.0.get(&colour)
    }
}

/// Shows a symbol in every widget of this colour.
pub fn choose(colour: LinkColour, symbol: InstrumentKey, cx: &mut App) {
    cx.update_global::<Links, _>(|links, _| links.0.insert(colour, symbol));
}
