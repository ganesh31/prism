# Sandbox-only Dhan and a laptop keychain

The MVP has no live orders and runs engine and app on one laptop, so we removed the live Dhan URL and the live/sandbox switch from the code: the adapter can only reach `https://sandbox.dhan.co`. Its request mapping matches live Dhan, so Phase 2 adds a URL rather than a new adapter. A reader of the spec ("same adapter as live Dhan") would expect a switch; there is none on purpose, so that no setting or bug can send an order to a live account.

For the same reason secrets live in the laptop's OS keychain, the desktop app reads the local API key from that keychain itself, and the engine refuses to start when no keychain is available.

## Consequences

- A headless VPS, planned for Phase 2 with live trading, usually has no keychain. It needs another `SecretStore` backend (for example systemd credentials or an encrypted file) and another way for the app to get the API key, such as a one-time pairing step.
- Until then, refusing to start without a keychain is correct and should not be "fixed" with an in-memory fallback.
