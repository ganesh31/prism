# P-25 chart widget: design

> **Out of date in part (1 Jan 2027):** P-45 comes first, and charts are then answered straight from Nuvama (ADR-0007). What it says about history depth, where larger candles are made, and replay no longer holds.

Approved by Ganesh on 1 Jan 2027. The rules are in `docs/SPEC.md` (Chart; Desktop app, Chart sync); this says why, and how it is built.

**Why:** the chart is where you trade in Prism. P-26 to P-30 and P-33 all draw on it or control it.

**Goals:** real candles that move with live prices; pan, zoom and crosshair at 60 fps; several charts that can be linked.

**Not here:** custom minutes and the interval remembered per symbol (P-26), volume pane and indicators (P-27), orders on the chart (P-28 to P-30), replay controls (P-33), history older than the engine has (P-45).

**It fails if** a price shown is wrong or from another symbol, a replay shows what is still to come, or the view jumps while you look at older candles.

## Approaches

Drawing:
- **Our own canvas (chosen).** The spec asks for it, and orders will be drawn and dragged on it.
- GPUI Kit's `CandlestickChart`: no pan or zoom.

History depth:
- **What the engine has (chosen by Ganesh):** 60 days of 1m, 5 years of daily.
- Fetching older candles while panning: engine and storage work, now P-45.

Where the candles of an interval are made:
- **In the app, from 1m candles (builder's call).** The chart keeps 1m candles and builds 5m, 15m and 1h with the engine's own `prism_feed::aggregate`. Changing between them needs no request, and a finished 1m candle from `/ws` corrects whatever ticks built, volume included.
- Asking the engine for each interval: the app would have to ask again whenever a candle ends, and each such request makes the engine ask Nuvama.

## Shape

- `chart/series.rs`: candles of one symbol and interval. No GPUI.
- `chart/view.rs`: which candles are on screen and where; prices and labels of the axes. No GPUI.
- `chart/draw.rs`: paints them.
- `chart.rs`: the widget's content: asks for history, hears ticks, handles the mouse.
- `charts.rs` keeps what the charts share: the active one, the four syncs and the crosshair.

Prices stay `Decimal`; only the distance from the bottom of the scale becomes a float, as pixels.
