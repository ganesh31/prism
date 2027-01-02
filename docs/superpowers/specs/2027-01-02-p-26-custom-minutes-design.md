# P-26: custom minutes — design

Approved by Ganesh on 2 January 2027.

**Goal:** a chart can show any number of minutes, not only the five on its buttons. The engine already serves them (P-45), so only the app changes.

**Not here:** an interval remembered per symbol. It was in the spec without a reason, and is dropped: two charts side by side, such as 1D and 5m, already keep their intervals whatever symbol is chosen, and a symbol that opens on an interval picked weeks ago is a surprise while you go through a watchlist. It can be added later without redoing anything.

## Approaches

- **A box after the buttons (chosen).** Always there, one step to use.
- **A dialog, as in OpenAlgo.** It also offers units and a list of favourites, which Prism doesn't have.
- **A button that opens a box.** Saves a little room in the header, costs a click each time.

## What it does

- A box after 1D, with "min" in it while it is empty. Type minutes, press Enter. `75` and `75m` are the same.
- While the chart shows such an interval the box says so (`75m`) and is highlighted. Clicking into it empties it for the next number.
- 1, 5, 15 and 60 select their buttons, and the box is empty again.
- From 1 minute to a full session of the chart's symbol: 375 for shares, 390 for F&O. Where that isn't known, as in a blank chart, up to a day. While anything else is typed the text is red and the allowed range stands beside the box; Enter then does nothing.
- Escape, or leaving the box, puts back what the chart shows.
- It is an interval like the others: saved with the chart, and given to every chart with Interval sync on. A chart whose symbol trades for less than that says why it is empty, in the engine's words.
- It has no part in Time range sync, both ways: panning or zooming it moves no other chart, and it stays where it is when they move (Ganesh, after trying it). Crosshair sync still includes it.

## How

`Chart` knows whether minutes are being typed: `typing` holds the text box and its window, or nothing. While nothing is typed the box is a button that says what the chart shows, so what is shown and what is typed can't be mixed up. Choosing an interval, Escape and leaving the box all end the typing. Whether the text is allowed is worked out from the text.

The text box has no right-click menu: on Linux that menu takes the focus, which would end the typing. Pasting with the keyboard works.

## Tests

- Reading the text: limits, spaces, `m`, a button's minutes, nonsense.
- In the app: typing loads the chart and comes back after a restart; the range for shares and F&O; Escape and leaving; a button after a typed interval; Interval sync; a popped-out chart; panning alone.
