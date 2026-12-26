//! The kinds of widget the workspace can hold (docs/adr/0006).

use serde::{Deserialize, Serialize};

/// One kind of widget. Its `name` is saved in users' layouts: never change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidgetKind {
    Watchlist,
    Chart,
    Orders,
    Positions,
    Trades,
}

impl WidgetKind {
    pub const ALL: [Self; 5] = [
        Self::Watchlist,
        Self::Chart,
        Self::Orders,
        Self::Positions,
        Self::Trades,
    ];

    /// The saved name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Watchlist => "watchlist",
            Self::Chart => "chart",
            Self::Orders => "orders",
            Self::Positions => "positions",
            Self::Trades => "trades",
        }
    }

    /// The name people see.
    pub fn title(self) -> &'static str {
        match self {
            Self::Watchlist => "Watchlist",
            Self::Chart => "Chart",
            Self::Orders => "Orders",
            Self::Positions => "Positions",
            Self::Trades => "Trades",
        }
    }

    /// Whether several may be open at once. There is one order book, so its
    /// widgets are one each.
    pub fn many(self) -> bool {
        matches!(self, Self::Watchlist | Self::Chart)
    }

    /// Whether it follows a link colour.
    pub fn linked(self) -> bool {
        matches!(self, Self::Watchlist | Self::Chart)
    }
}

/// Ties widgets together: choosing a symbol in one changes the others of its
/// colour. The names are saved in users' layouts: never change them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkColour {
    Blue,
    Orange,
    Green,
    Purple,
}

impl LinkColour {
    pub const ALL: [Self; 4] = [Self::Blue, Self::Orange, Self::Green, Self::Purple];

    pub fn title(self) -> &'static str {
        match self {
            Self::Blue => "Blue",
            Self::Orange => "Orange",
            Self::Green => "Green",
            Self::Purple => "Purple",
        }
    }

    /// Middle tones, to be seen on a light and on a dark background.
    pub fn rgb(self) -> u32 {
        match self {
            Self::Blue => 0x3b82f6,
            Self::Orange => 0xf97316,
            Self::Green => 0x22a55b,
            Self::Purple => 0xa855f7,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WidgetKind::*;
    use super::*;

    #[test]
    fn every_kind_has_its_saved_name() {
        let names = [
            (Watchlist, "watchlist"),
            (Chart, "chart"),
            (Orders, "orders"),
            (Positions, "positions"),
            (Trades, "trades"),
        ];
        assert_eq!(WidgetKind::ALL, names.map(|(kind, _)| kind));
        for (kind, name) in names {
            assert_eq!(kind.name(), name);
        }
    }

    #[test]
    fn only_watchlists_and_charts_open_twice() {
        for kind in WidgetKind::ALL {
            let expected = matches!(kind, Watchlist | Chart);
            assert_eq!(kind.many(), expected, "{kind:?}");
            assert_eq!(kind.linked(), expected, "{kind:?}");
        }
    }
}
