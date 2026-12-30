//! The icons the app draws: the kit's default ones and a few it leaves out.

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

pub const LINK: &str = "icons/link.svg";

icon_assets!(Own, [Link]);

pub struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match Own.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok([Own.list(path)?, Assets.list(path)?].concat())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A missing one is drawn as nothing, without an error.
    #[test]
    fn the_app_has_its_icons() {
        for path in [LINK, "icons/plus.svg", "icons/external-link.svg"] {
            assert!(Icons.load(path).unwrap().is_some(), "{path}");
        }
    }
}
