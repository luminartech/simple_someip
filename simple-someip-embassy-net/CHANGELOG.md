# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0](https://github.com/luminartech/simple_someip/compare/simple-someip-embassy-net-v0.2.0...simple-someip-embassy-net-v0.3.0) - 2026-12-22

### Added

- *(server)* [**breaking**] track the found instances in the server and find them again when gone
- *(server)* report each Offer and StopOffer to an observer

### Changed

- *(server)* [**breaking**] hold the offered service in one Option<Offering>

### Fixed

- *(deps)* [**breaking**] move to heapless 0.9.4 and embassy-net 0.9 to clear nine RUSTSEC advisories

## [0.2.0](https://github.com/luminartech/simple_someip/compare/v0.1.0...v0.2.0) - 2026-09-29

### Added

- [**breaking**] mark the public error enums non-exhaustive, make the E2E caps configurable
- *(client)* [**breaking**] key service registry by device IP

### Documentation

- Sweep WireFormat prose, tighten tests, add 0.9.0 CHANGELOG

### Fixed

- *(server)* [**breaking**] return a GAT from for_each_subscriber so EventPublisher futures are Send

## [0.1.0](https://github.com/luminartech/simple_someip/releases/tag/v0.1.0) - 2026-06-29

### Added

- *(server)* thread recv+announce send-scratch through run_with_buffers; run future 7696->3528 B (#125 PR3 T2+T3)
- *(client)* move socket-loop buffer out of the future via BufferProvider; oversize drop/reject ([#125](https://github.com/luminartech/simple_someip/pull/125))

### Fixed

- *(lint,docs)* nightly clippy, intra-doc links, + rustfmt on the consolidated branch
- *(client)* make inbound-oversize drop+survive real on embassy-net; doc + test cleanup ([#125](https://github.com/luminartech/simple_someip/pull/125))

### Other

- *(embassy-net)* add missing non_sd_observer field to ServerDeps inits
- rustfmt + clippy cleanup over the #124 base
- phase 21: collapse [Unreleased] into [0.8.0]
- phase 21b + 21F: Server constructor reshape + SubscriptionHandle GATs
- phase 21 cleanup: address adversarial review
- phase 20 cleanup: correct embassy-sync dep-version comment
- phase 20 cleanup: tests for new code + Copilot review fixes
- phase 20 cleanup: changelog [Unreleased] + final verification
- phase 20 cleanup: MED clusters A/B/C/D
- phase 20 cleanup: workspace clippy + embassy-net adapter soundness
- phase 19g: SOME/IP Client+Server roundtrip over embassy-net loopback
- phase 19e: adapter-level loopback test (LoopbackDriver pair + UDP roundtrip)
- phase 19c: EmbassyNetSocket send/recv via poll_send_to / poll_recv_from
- phase 19b: EmbassyNetFactory + SocketPool storage
- phase 19a: scaffold simple-someip-embassy-net workspace member
