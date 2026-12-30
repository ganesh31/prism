# Prism

Prism is a desktop trading platform for Indian markets: an engine that talks to brokers, and an app where you trade from the chart.

## Brokers

**Broker plugin**:
One broker's integration, declaring what it can do (its capabilities) and whether you are logged in to it.
_Avoid_: Adapter, connector, integration

**Capability**:
Something a broker plugin can do: live data, history, orders, sandbox, or pushing order updates itself.
_Avoid_: Feature, flag

**Active broker**:
The one broker you are logged in to for orders; Prism shows its orders, positions and trades. Changing broker means logging in to another one.
_Avoid_: Order slot, current broker, selected broker

**Usual broker**:
Where orders go when no replay is running: the active broker or, in paper mode, the paper broker.
_Avoid_: Default broker, real broker

**Paper mode**:
The setting that sends orders to the paper broker instead of the active broker.
_Avoid_: Analyze mode, simulation mode

**Start screen**:
Where you choose, each time the app opens, where orders go: Paper trading (paper mode) or an order broker. Switch in the bar leads back to it.
_Avoid_: Login page, broker picker, home

**Data source**:
The broker that supplies live ticks and history; Nuvama in the MVP, whichever broker is active. The app speaks of live prices, and does not list it as a broker.
_Avoid_: Data slot, feed broker

**Broker session**:
Everything tied to one broker plugin's login and account: its secrets, connection, status, orders, positions and P&L. Sessions never share state.
_Avoid_: Connection, login

**Session status**:
Whether a broker is Logged in, Expired or Not set up.
_Avoid_: Login state, auth status

## Market data

**Symbol master**:
The one list of instruments Prism knows, each matched to its id at every broker.
_Avoid_: Master contract, scrip master, symtoken

**Data only**:
An instrument you can chart but not trade, because no order broker lists it; indices are always data only.
_Avoid_: View only, chart only

**Market calendar**:
Which days the exchange trades and at what times, including holidays and special sessions.
_Avoid_: Holiday list, trading hours

**Session** (market):
One trading day's hours on the exchange, from the open (09:15 on a normal day) to the close. Not a broker session.
_Avoid_: Trading day, market hours

**Replay**:
Playing a past session's stored candles back through the feed as ticks, against a paper broker of its own.
_Avoid_: Backtest, simulation

## Orders

**Order book**:
A broker's list of today's orders. Prism shows the active broker's order book and keeps none of its own.
_Avoid_: OMS book, local book

**Broker order id**:
The id a broker assigns to an order; with the broker's name, it is how Prism refers to an order.
_Avoid_: Client order id, exchange order id

**Order tag**:
The one-off id Prism sends with a new order so a retry can find it instead of placing it twice.
_Avoid_: Client order id, correlation id

**Paper broker**:
Prism's own simulated broker, which fills orders against the live or replayed feed without money moving.
_Avoid_: Simulator, mock broker

**Square-off**:
Closing every open MIS position before the session ends; the paper broker does it at 15:15.
_Avoid_: Auto-exit, liquidation

**Expiry settlement**:
Closing a position in a contract that has stopped trading for good, at its last price.
_Avoid_: Auto-close, expiry square-off

**Paper day**:
The day paper's order book and realised P&L cover, starting at 09:00 IST.
_Avoid_: Session, calendar day

**Kill switch**:
The control that blocks every new order and modify, at the active broker and in paper, until it is turned off; cancels still go through.
_Avoid_: Panic button, halt

**Sandbox**:
A broker's test environment that accepts orders with test credentials and never trades real money.
_Avoid_: Test mode, demo account

## App

**Bar**:
The strip at the top of the main window that always shows the engine and the kill switch and, past the start screen, live prices and where orders go. It is not a widget.
_Avoid_: Toolbar, header, status bar

**Workspace**:
Everything the app shows below the bar: the widgets, how they are arranged, and the windows they are popped out into.
_Avoid_: Fixed layout, dashboard

**Widget**:
One self-contained part of the workspace, such as a chart or the positions, which can be moved, popped out and set up on its own.
_Avoid_: Panel, pane, view

**Pop out**:
Moving a widget into a window of its own; closing that window puts it back.
_Avoid_: Detach, undock, float

**Active chart**:
The chart last clicked, in any window; a symbol chosen in a watchlist shows there.
_Avoid_: Focused chart, current chart, link colour

**Chart sync**:
The setting that makes every chart in the workspace follow the active one, for example in its symbol.
_Avoid_: Link, group, channel

**Order pad**:
The one form in the app where an order is filled in and sent; the mini ticket is the MVP's.
_Avoid_: Order window, order entry
