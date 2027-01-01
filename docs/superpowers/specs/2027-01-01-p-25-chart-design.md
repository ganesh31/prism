# P-25 chart widget: design

Approved by Ganesh on 1 Jan 2027, and again the same day after P-45 (no stored candles, no replay). The rules are in `docs/SPEC.md` (Chart; Candles; Desktop app, Chart sync); this says why, and how it is built.

**Why:** the chart is where you trade in Prism. P-26 to P-30 all draw on it or control it.

**Goals:** real candles that move with live prices; pan, zoom and crosshair at 60 fps; several charts that can be linked.

**Not here:** typed minutes and the interval per symbol (P-26), volume pane and indicators (P-27), orders on the chart (P-28 to P-30).

**It fails if** a price shown is wrong or from another symbol, a gap is hidden, or the view jumps while you look at older candles.

## Approaches

Drawing:
- **Our own canvas (chosen).** The spec asks for it, and orders will be drawn and dragged on it.
- GPUI Kit's `CandlestickChart`: no pan or zoom.

Where the candles of an interval come from:
- **The engine, for each interval (chosen).** Changing it loads again, about 0.1 to 0.4 s.
- Built in the app from 1m candles: a page of 1m is four days, so 1h would take dozens of requests.

The candle now forming:
- **From ticks (chosen).** Nuvama sends nothing of a new minute for its first half. When the candle's time is up, also without a tick, the newest page is asked for, and its finished candles replace ours.
- Asking every few seconds: many requests, and still half a minute behind.

## Shape

- `chart/series.rs`: the candles of one symbol and interval, and how pages and ticks go into them. No GPUI.
- `chart/view.rs`: which candles are on screen and where; prices and labels of the axes. No GPUI.
- `chart/draw.rs`: paints them.
- `chart.rs`: the widget's content: asks for history, hears ticks, handles the mouse.
- `charts.rs` keeps what the charts share: the active one, the four syncs and the crosshair.

State is explicit: one type says how the newest page stands, another how the older ones do. Each holds the task that will change it, so leaving a state drops its task, and a late answer with it.

Prices stay `Decimal`; only pixel distances and zoom factors are floats.
