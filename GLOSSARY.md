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

**Paper mode**:
The setting that sends orders to the paper broker instead of the active broker.
_Avoid_: Analyze mode, simulation mode

**Data source**:
The broker that supplies live ticks and history; Nuvama in the MVP, whichever broker is active.
_Avoid_: Data slot, feed broker

**Broker session**:
Everything tied to one broker plugin's login and account: its secrets, connection, status, orders, positions and P&L. Sessions never share state.
_Avoid_: Connection, login

**Session status**:
Whether a broker is Logged in, Expired or Not set up.
_Avoid_: Login state, auth status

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

**Sandbox**:
A broker's test environment that accepts orders with test credentials and never trades real money.
_Avoid_: Test mode, demo account
