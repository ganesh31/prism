# One active broker at a time, paper as a mode, isolated sessions

Prism is logged in to one **active broker** at a time, as OpenAlgo is: changing broker means logging in to another one, which logs the old one out and stops its feed. Paper trading is a **paper mode**, like OpenAlgo's analyze mode: orders go to the paper broker instead of the active broker. We chose this over the M1 picker (separate data and order slots switched at runtime, with orders left at an old broker still shown) because several live sessions make it easy for one broker's state to leak into another's view, and because a window per broker or account, the richer alternative, is a Phase 2 feature.

## MVP exception

The Dhan sandbox has no market data and Nuvama may not take orders in the MVP, so Nuvama is the data source in every mode and runs alongside the active broker. In Phase 2 the active broker supplies its own data, and Nuvama becomes an active broker like any other.

The app does not show Nuvama as a second broker meanwhile: it says only whether there are live prices, with Nuvama's login beside it.

## Choosing at the start

You choose where orders go on a start screen each time the app opens, paper trading or an order broker, and go back there to change it (26 Dec 2026). OpenAlgo asks for a broker in the same way, but keeps paper as a switch in its top bar, since paper there needs a broker's login for its prices. We offer paper as one of the choices because Prism has no live orders yet and paper's prices come from Nuvama whatever you choose. A first version had a list of brokers and a mode menu in the bar; it made one choice look like several. When live brokers arrive and bring their own data (Phase 2), look at this again.

## Session isolation

Nothing from one broker session is read, written or counted by another; a session is one plugin's login and account, and paper, Dhan sandbox and live Dhan are each a separate session.

- Adapters never read the keychain: the engine hands each one only its own entries. Live Dhan (Phase 2) gets `dhan.*` names, separate from `dhan_sandbox.*`, so a sandbox token never reaches a live URL.
- Each adapter owns its HTTP client, cookie jar and rate-limit state.
- A login callback is accepted only against a one-time pending login, created when that broker's login starts, valid for 10 minutes and used up by the first login that succeeds; a failed callback leaves it in place. (Amended in M2: this replaced a `state` parameter, because Nuvama does not echo one back. The pending login cannot tell whose login a callback carries, so a session for any account but the one last used is held in memory until you confirm it with the engine's API key, #34.)
- Day P&L and the daily loss limit (Phase 2) are counted per broker; the kill switch covers the active broker and paper.

## Consequences

- Logging in to another broker while orders are open at the current one warns first: those orders keep running there but leave Prism's view.
- Orders, positions and trades come from the active broker only, or from paper in paper mode.
- Order rows and modify and cancel requests carry `broker`, so a Phase 2 merged book does not change the API; a request for another broker is refused.
- The M1 picker (P-05) becomes the active broker plus a paper-mode switch in P-37.
