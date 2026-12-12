quinn-proto 0.11.19 from crates.io, with one change for v2node's Brutal congestion control:

- `congestion::Controller::pacing_rate()` (default `None`): a pacing rate in bytes per second.
- `connection::pacing::Pacer::delay_at_rate`: a token bucket of 2 ms of that rate (at least 10
  datagrams), as quic-go's pacer, used by `Connection::poll_transmit` instead of the
  window-derived pacing when the controller gives a rate.

Controllers that keep the default (cubic, new_reno, bbr) behave exactly as upstream.
