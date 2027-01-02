//! Draws a chart: first a picture of it in points, then that on the screen.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    App, BorderStyle, Bounds, ContentMask, Edges, Hsla, Pixels, Point, ShapedLine, TextAlign,
    TextRun, Window, fill, point, px, quad, size, transparent_black,
};
use prism_core::{Candle, ist};
use rust_decimal::Decimal;

use super::series::Interval;
use super::view::{Scale, View, time_labels};
use crate::quotes;

/// The width of the prices on the right, and the height of the times below.
pub const PRICE_AXIS: f32 = 72.;
pub const TIME_AXIS: f32 = 20.;
/// The text on them, and the height of its line.
const TEXT: f32 = 11.;
const LINE: f32 = 16.;

/// A candle, from the plot's top left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drawn {
    /// Its middle.
    pub x: f32,
    /// Of the line from its high to its low.
    pub wick: (f32, f32),
    /// Of the box between its open and its close.
    pub body: (f32, f32),
    pub rises: bool,
}

/// A place on an axis with its text.
pub type Label = (f32, String);

/// Everything that is drawn, from the plot's top left.
#[derive(Debug, Default, PartialEq)]
pub struct Picture {
    /// The width of a candle's box.
    pub body: f32,
    pub candles: Vec<Drawn>,
    pub prices: Vec<Label>,
    pub times: Vec<Label>,
    /// The last price, and whether its candle rises.
    pub last: Option<(Label, bool)>,
    /// The crosshair's upright line and its level one.
    pub cross: (Option<Label>, Option<Label>),
}

/// What the crosshair is on. Either part can be out of view.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cross {
    pub candle: Option<usize>,
    pub price: Option<Decimal>,
}

/// Draws the candles in view, over a plot of this size. Empty without any.
pub fn picture(
    bars: &[Candle],
    interval: Interval,
    view: &View,
    (width, height): (f32, f32),
    cross: Cross,
) -> Picture {
    let count = bars.len();
    let shown = view.visible(width, count);
    let Some(scale) = Scale::fit(&bars[shown.clone()]) else {
        return Picture::default();
    };
    if width <= 0. || height <= 0. {
        return Picture::default();
    }
    let x = |i| view.x(i, width, count);
    let y = |price| scale.y(price, height);
    let candle = |i: usize| {
        let bar = &bars[i];
        let (top, bottom) = (y(bar.open.max(bar.close)), y(bar.open.min(bar.close)));
        // At least a point high, around its middle.
        let more = (1. - (bottom - top)).max(0.) / 2.;
        Drawn {
            x: x(i),
            wick: (y(bar.high), y(bar.low)),
            body: (top - more, bottom + more),
            rises: bar.close >= bar.open,
        }
    };
    let mark = |price: Decimal| {
        let inside = scale.low <= price && price <= scale.high;
        inside.then(|| (y(price), quotes::price(price)))
    };
    let upright = cross.candle.filter(|i| shown.contains(i)).map(|i| {
        let format = match interval {
            Interval::Day => "%-d %b %Y",
            Interval::Minutes(_) => "%-d %b %H:%M",
        };
        let time = bars[i].time.with_timezone(&ist());
        (x(i), time.format(format).to_string())
    });
    let prices = scale.lines(height).into_iter().filter_map(mark);
    let times = time_labels(bars, shown.clone(), interval, x).into_iter();
    Picture {
        body: (view.bar * 0.7).max(1.),
        candles: shown.clone().map(candle).collect(),
        prices: prices.collect(),
        times: times.map(|(i, text)| (x(i), text)).collect(),
        last: bars
            .last()
            .and_then(|last| Some((mark(last.close)?, last.close >= last.open))),
        cross: (upright, cross.price.and_then(mark)),
    }
}

/// The part of a chart that holds the candles.
pub fn plot(chart: Bounds<Pixels>) -> Bounds<Pixels> {
    let room = |all: Pixels, axis: f32| (all - px(axis)).max(px(0.));
    Bounds {
        origin: chart.origin,
        size: size(
            room(chart.size.width, PRICE_AXIS),
            room(chart.size.height, TIME_AXIS),
        ),
    }
}

/// Puts a picture on the screen. One that is not `live` is grey.
pub fn paint(
    picture: &Picture,
    chart: Bounds<Pixels>,
    live: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let theme = cx.theme();
    let (muted, line, paper) = (theme.muted_foreground, theme.border, theme.background);
    let (bullish, bearish) = (theme.chart_bullish, theme.chart_bearish);
    let color = |rises: bool| match (live, rises) {
        (false, _) => muted,
        (true, true) => bullish,
        (true, false) => bearish,
    };
    let (up, down) = (color(true), color(false));
    let plot = plot(chart);
    let (left, top) = (plot.origin.x, plot.origin.y);
    let (width, height) = (plot.size.width, plot.size.height);
    let rect = |x: f32, y: f32, wide: f32, high: f32| {
        Bounds::new(point(left + px(x), top + px(y)), size(px(wide), px(high)))
    };
    let level = |y: f32, color: Hsla, style: BorderStyle| {
        let edge = Edges {
            top: px(1.),
            ..Default::default()
        };
        let at = Bounds::new(point(left, top + px(y)), size(width, px(1.)));
        quad(at, px(0.), transparent_black(), edge, color, style)
    };
    let upright = |x: f32, color: Hsla, style: BorderStyle| {
        let edge = Edges {
            left: px(1.),
            ..Default::default()
        };
        let at = Bounds::new(point(left + px(x), top), size(px(1.), height));
        quad(at, px(0.), transparent_black(), edge, color, style)
    };

    window.with_content_mask(Some(ContentMask { bounds: plot }), |window| {
        window.paint_layer(|window| {
            for (y, _) in &picture.prices {
                window.paint_quad(level(*y, line, BorderStyle::Solid));
            }
            for (x, _) in &picture.times {
                window.paint_quad(upright(*x, line, BorderStyle::Solid));
            }
        });
        // One layer for each kind: none is over another of its kind.
        window.paint_layer(|window| {
            for candle in &picture.candles {
                let (high, low) = candle.wick;
                let wick = rect(candle.x - 0.5, high, 1., low - high);
                window.paint_quad(fill(wick, if candle.rises { up } else { down }));
            }
        });
        window.paint_layer(|window| {
            for candle in &picture.candles {
                let (high, low) = candle.body;
                let body = rect(candle.x - picture.body / 2., high, picture.body, low - high);
                window.paint_quad(fill(body, if candle.rises { up } else { down }));
            }
        });
        if let Some(((y, _), rises)) = &picture.last {
            window.paint_quad(level(*y, color(*rises), BorderStyle::Dashed));
        }
        let (x, y) = &picture.cross;
        if let Some((x, _)) = x {
            window.paint_quad(upright(*x, muted, BorderStyle::Dashed));
        }
        if let Some((y, _)) = y {
            window.paint_quad(level(*y, muted, BorderStyle::Dashed));
        }
    });

    window.with_content_mask(Some(ContentMask { bounds: chart }), |window| {
        let mut price = |(y, text): &Label, ink: Hsla, box_color: Option<Hsla>| {
            let at = point(plot.right(), top + px(*y) - px(LINE / 2.));
            if let Some(color) = box_color {
                let room = Bounds::new(at, size(px(PRICE_AXIS), px(LINE)));
                window.paint_quad(fill(room, color));
            }
            let text = shaped(text, ink, window);
            write(&text, at + point(px(6.), px(0.)), window, cx);
        };
        for label in &picture.prices {
            price(label, muted, None);
        }
        if let Some((label, rises)) = &picture.last {
            price(label, paper, Some(color(*rises)));
        }
        if let Some(label) = &picture.cross.1 {
            price(label, paper, Some(muted));
        }
        let mut time = |(x, text): &Label, ink: Hsla, box_color: Option<Hsla>| {
            let text = shaped(text, ink, window);
            let wide = text.width() + px(8.);
            // Whole, also at an edge.
            let most = (plot.right() - wide).max(left);
            let from = (left + px(*x) - wide / 2.).clamp(left, most);
            let at = point(from, plot.bottom() + px((TIME_AXIS - LINE) / 2.));
            if let Some(color) = box_color {
                window.paint_quad(fill(Bounds::new(at, size(wide, px(LINE))), color));
            }
            write(&text, at + point(px(4.), px(0.)), window, cx);
        };
        for label in &picture.times {
            time(label, muted, None);
        }
        if let Some(label) = &picture.cross.0 {
            time(label, paper, Some(muted));
        }
    });
}

fn shaped(text: &str, color: Hsla, window: &Window) -> ShapedLine {
    let run = TextRun {
        len: text.len(),
        font: window.text_style().font(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let text = text.to_owned().into();
    window
        .text_system()
        .shape_line(text, px(TEXT), &[run], None)
}

fn write(text: &ShapedLine, at: Point<Pixels>, window: &mut Window, cx: &mut App) {
    // It fails only if a glyph can't be drawn, which leaves that one out.
    text.paint(at, px(LINE), TextAlign::Left, None, window, cx)
        .ok();
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    const FIVE: Interval = Interval::Minutes(5);

    fn bar(time: &str, [open, high, low, close]: [Decimal; 4]) -> Candle {
        Candle {
            time: format!("2026-12-28T{time}:00+05:30").parse().unwrap(),
            open,
            high,
            low,
            close,
            volume: 1,
        }
    }

    fn two() -> [Candle; 2] {
        [
            bar("09:55", [dec!(100), dec!(110), dec!(100), dec!(105)]),
            bar("10:00", [dec!(105), dec!(106), dec!(101), dec!(102)]),
        ]
    }

    /// 10 points a candle with the last one at the edge, and 99.5 to 110.5
    /// over 110 points.
    fn drawn(bars: &[Candle], cross: Cross) -> Picture {
        let view = View {
            bar: 10.,
            ahead: 0.,
        };
        picture(bars, FIVE, &view, (100., 110.), cross)
    }

    #[test]
    fn candles_are_boxes_with_lines() {
        let picture = drawn(&two(), Cross::default());
        assert_eq!(picture.body, 7.);
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        let [first, second] = picture.candles[..] else {
            panic!("two candles")
        };
        assert!(near(first.x, 85.) && near(second.x, 95.));
        assert!(near(first.wick.0, 5.) && near(first.wick.1, 105.));
        assert!(near(first.body.0, 55.) && near(first.body.1, 105.));
        assert!(first.rises && !second.rises);
        assert!(near(second.body.0, 55.) && near(second.body.1, 85.));
    }

    #[test]
    fn a_box_can_be_seen_at_any_size() {
        let flat = [bar("10:00", [dec!(100); 4])];
        let view = View { bar: 1., ahead: 0. };
        let picture = picture(&flat, FIVE, &view, (100., 110.), Cross::default());
        assert_eq!(picture.body, 1.);
        let (top, bottom) = picture.candles[0].body;
        assert!((bottom - top - 1.).abs() < 0.01);
        assert!(picture.candles[0].rises, "an unchanged one is not a fall");
    }

    #[test]
    fn the_last_price_is_marked_if_it_is_in_view() {
        let (label, rises) = drawn(&two(), Cross::default()).last.unwrap();
        assert!((label.0 - 85.).abs() < 0.01);
        assert_eq!((&*label.1, rises), ("102.00", false));
        // Panned back to the first candle alone, which never traded at 90.
        let bars = [
            two()[0].clone(),
            bar("10:00", [dec!(105), dec!(105), dec!(90), dec!(90)]),
        ];
        let view = View {
            bar: 10.,
            ahead: -1.,
        };
        let picture = picture(&bars, FIVE, &view, (100., 110.), Cross::default());
        assert_eq!(picture.candles.len(), 1);
        assert_eq!(picture.last, None);
    }

    #[test]
    fn the_crosshair_says_time_and_price() {
        let cross = Cross {
            candle: Some(1),
            price: Some(dec!(105)),
        };
        let (upright, level) = drawn(&two(), cross).cross;
        assert_eq!(upright.unwrap(), (95., "28 Dec 10:00".into()));
        let level = level.unwrap();
        assert!((level.0 - 55.).abs() < 0.01);
        assert_eq!(level.1, "105.00");
        let far = Cross {
            candle: None,
            price: Some(dec!(300)),
        };
        assert_eq!(drawn(&two(), far).cross, (None, None));
        let view = View::default();
        let first = Cross {
            candle: Some(0),
            price: None,
        };
        let day = picture(&two(), Interval::Day, &view, (100., 110.), first);
        assert_eq!(day.cross.0.unwrap().1, "28 Dec 2026");
    }

    #[test]
    fn without_candles_or_room_there_is_no_picture() {
        assert_eq!(drawn(&[], Cross::default()).candles, []);
        for size in [(0., 0.), (100., 0.), (0., 100.)] {
            let none = picture(&two(), FIVE, &View::default(), size, Cross::default());
            assert_eq!(none, Picture::default());
        }
    }

    #[test]
    fn odd_prices_are_drawn_too() {
        let odd = [dec!(0), dec!(0.01), dec!(-37.63), dec!(99999999.95)];
        for low in odd {
            for high in odd.into_iter().filter(|high| *high >= low) {
                let bars = [bar("10:00", [low, high, low, high])];
                let picture = drawn(&bars, Cross::default());
                let candle = picture.candles[0];
                assert!(0. < candle.wick.0 && candle.wick.0 <= candle.wick.1);
                assert!(candle.wick.1 < 110., "{low} to {high}");
                assert!(picture.last.is_some() && picture.prices.len() <= 3);
            }
        }
    }
}
