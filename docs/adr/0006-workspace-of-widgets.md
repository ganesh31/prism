# The app is a workspace of widgets

The first spec had one fixed layout. Every part of the app except one thin bar is now a **widget** that can be moved, popped out into its own window and customized. This is decided before the first screen is built, because every later app ticket builds on it.

We use GPUI Kit's dock for splits, tabs, dragging, resizing and saving. A dock of our own would repeat all of that, and freely floating tiles waste space and need tidying by hand.

## Rules

- Every screen part is a widget kind with a name, a title and whether many may be open. The names are saved in users' layouts, so they never change.
- A widget never knows which window it is in and never opens its own engine connection.
- A popped-out widget stays in the dock's layout, hidden, while its own window draws it. That is how it keeps its state and returns to the same place. The dock has no pop-out of its own.
- The bar is the exception: the kill switch, mode and engine status can't be closed or lost.
- One order pad in the whole app, as in OpenAlgo, whose order form blocks the page. Two half-filled orders on two screens invite sending the wrong one.

## Consequences

- Several charts and watchlists at once are part of the MVP. A watchlist drives the active chart, the one last clicked, and chart sync can show one symbol in all, both as in OpenAlgo (30 Dec 2026). This replaced link colours: each new widget had to be given the right one by hand. The price is that two groups of charts can't follow two symbols.
- Saved layouts must keep opening in later versions, so the file carries a version number.
- We depend on GPUI Kit's dock and its saved format; both stay on 1.x.
