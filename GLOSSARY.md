# Prism

Prism is a desktop trading platform for Indian markets: an engine that talks to brokers, and an app where you trade from the chart.

## Brokers

**Broker plugin**:
One broker's integration, declaring what it can do (its capabilities) and whether you are logged in to it.
_Avoid_: Adapter, connector, integration

**Capability**:
Something a broker plugin can do: live data, history, orders, sandbox, or pushing order updates itself.
_Avoid_: Feature, flag

**Data slot**:
The picker's choice of which broker supplies live ticks and history.
_Avoid_: Data source, feed broker

**Order slot**:
The picker's choice of which broker receives orders; paper is one of its options.
_Avoid_: Execution broker setting, order route

**Picker**:
The setting that fills the data slot and the order slot, or one broker for both.
_Avoid_: Broker selector

**Session status**:
Whether a broker is Logged in, Expired or Not set up.
_Avoid_: Login state, auth status

## Orders

**Client order id**:
The id Prism gives an order before any broker sees it, and the one the app uses for that order's whole life.
_Avoid_: Order id (ambiguous), engine id

**Broker order id**:
The id a broker assigns once it accepts an order, kept alongside the client order id.
_Avoid_: Exchange order id

**Paper broker**:
Prism's own simulated broker, which fills orders against the live or replayed feed without money moving.
_Avoid_: Simulator, mock broker

**Sandbox**:
A broker's test environment that accepts orders with test credentials and never trades real money.
_Avoid_: Test mode, demo account
