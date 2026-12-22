# Changelog







## [3.0.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v3.0.0...indexer-service-rs-v3.0.1) (2026-12-22)


### Bug Fixes

* **service:** cap graph-node reply size on paid queries ([#1276](https://github.com/graphprotocol/indexer-rs/issues/1276)) ([c47a20c](https://github.com/graphprotocol/indexer-rs/commit/c47a20cd76e4a0e3d3d9385e10d70748a4fc6897))
* **service:** cap reply size on status, health and network ([#1283](https://github.com/graphprotocol/indexer-rs/issues/1283)) ([da7da72](https://github.com/graphprotocol/indexer-rs/commit/da7da72f88c80ad10843a0a246875ec03d3e3392))
* **service:** stop /cost callers growing the service's memory ([#1236](https://github.com/graphprotocol/indexer-rs/issues/1236)) ([2e36051](https://github.com/graphprotocol/indexer-rs/commit/2e360519d77f7cd387c54e8154c6756261378a2c))

## [3.0.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.2.2...indexer-service-rs-v3.0.0) (2026-12-16)


### ⚠ BREAKING CHANGES

* rename tap-agent to graph-tally-agent  ([#1170](https://github.com/graphprotocol/indexer-rs/issues/1170))
* **tap-agent:** use graph-tally crates and the GraphTallyAggregat service ([#1168](https://github.com/graphprotocol/indexer-rs/issues/1168))
* **dips:** the DIPs migration deletes the old indexing_agreements table, and config loading is stricter for everyone, rejecting zero for the metrics port and size limits.

### Features

* **dips:** introduce recurring on-chain Direct Indexing Payments ([#1038](https://github.com/graphprotocol/indexer-rs/issues/1038)) ([85b6d86](https://github.com/graphprotocol/indexer-rs/commit/85b6d867786b603aceb5ce74a41d7677c18e4019))
* rename tap-agent to graph-tally-agent  ([#1170](https://github.com/graphprotocol/indexer-rs/issues/1170)) ([199baf9](https://github.com/graphprotocol/indexer-rs/commit/199baf99c18523f22e5eb4553c61701bab57d1eb))
* **service:** let DIPs read callers from trusted proxies ([#1166](https://github.com/graphprotocol/indexer-rs/issues/1166)) ([a9a13eb](https://github.com/graphprotocol/indexer-rs/commit/a9a13ebed9ca7a7c89f68ce6e4587a339ceb1e28))
* **tap-agent:** use graph-tally crates and the GraphTallyAggregat service ([#1168](https://github.com/graphprotocol/indexer-rs/issues/1168)) ([605d242](https://github.com/graphprotocol/indexer-rs/commit/605d24206707152d987e690b8819757aa6e4154e))


### Bug Fixes

* **dips:** advertise only enabled and priced networks ([#1129](https://github.com/graphprotocol/indexer-rs/issues/1129)) ([e48bcb7](https://github.com/graphprotocol/indexer-rs/commit/e48bcb77afce88bf3730ba73cf7bc559cfa336a1))
* **dips:** count only trusted proposals toward the DIPs limit ([#1164](https://github.com/graphprotocol/indexer-rs/issues/1164)) ([716a18b](https://github.com/graphprotocol/indexer-rs/commit/716a18b9218f444ef4a173423fba43a5219c78e6))
* **service:** answer per-IP DIPs refusals with a gRPC error ([#1165](https://github.com/graphprotocol/indexer-rs/issues/1165)) ([77c834c](https://github.com/graphprotocol/indexer-rs/commit/77c834c015dff003e29768e3d16888676f74f700))
* **service:** forget idle IPs in the DIPs per-IP rate limiter ([#1161](https://github.com/graphprotocol/indexer-rs/issues/1161)) ([16dff62](https://github.com/graphprotocol/indexer-rs/commit/16dff621f9eff54ad534ffdc1b0fb8fd8c683a26))
* **service:** forget idle IPs in the HTTP rate limiters ([#1162](https://github.com/graphprotocol/indexer-rs/issues/1162)) ([c2060df](https://github.com/graphprotocol/indexer-rs/commit/c2060dfac6688ead9b9c3de44d9dff8c66c07ee7))
* **service:** refuse receipts for another deployment ([#1176](https://github.com/graphprotocol/indexer-rs/issues/1176)) ([3152493](https://github.com/graphprotocol/indexer-rs/commit/315249313e911f689732c5ce3fbaa9776ed9cd3f))
* **service:** stop crafted queries from crashing the indexer service ([#1177](https://github.com/graphprotocol/indexer-rs/issues/1177)) ([4761819](https://github.com/graphprotocol/indexer-rs/commit/47618190c5bc284b53f6d6d122ebc73d30a09801))
* **service:** stop huge request bodies exhausting memory ([#1174](https://github.com/graphprotocol/indexer-rs/issues/1174)) ([bb50e04](https://github.com/graphprotocol/indexer-rs/commit/bb50e048e0f7fa6b27172a748bb0d28b9fa4b3e8))
* update prometheus label API usage for prometheus 0.14 ([#1081](https://github.com/graphprotocol/indexer-rs/issues/1081)) ([be6f2be](https://github.com/graphprotocol/indexer-rs/commit/be6f2bed606bbadde419adb82d792e8d899c2860))
* **watcher:** retry the initial fetch of network subgraph watchers ([#1167](https://github.com/graphprotocol/indexer-rs/issues/1167)) ([bd5db8f](https://github.com/graphprotocol/indexer-rs/commit/bd5db8fd12d434ad211e13e3e3bdb24009ac12bc))

## [2.2.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.2.1...indexer-service-rs-v2.2.2) (2026-11-23)


### Bug Fixes

* ship Debian trixie runtime images ([#1127](https://github.com/graphprotocol/indexer-rs/issues/1127)) ([e1df064](https://github.com/graphprotocol/indexer-rs/commit/e1df064c1657fad811580bd23d2dce43b5aa4161))

## [2.2.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.2.0...indexer-service-rs-v2.2.1) (2026-07-16)


### Performance Improvements

* stop querying the network subgraph on every TAP receipt ([#1069](https://github.com/graphprotocol/indexer-rs/issues/1069)) ([60c3314](https://github.com/graphprotocol/indexer-rs/commit/60c3314f38a20dd0fa85b70596e74b82f32caa03))

## [2.2.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.1.0...indexer-service-rs-v2.2.0) (2026-06-03)


### Features

* advertise DIPs prices via /dips/info endpoint ([#1037](https://github.com/graphprotocol/indexer-rs/issues/1037)) ([6abdf97](https://github.com/graphprotocol/indexer-rs/commit/6abdf97f949a23d91fa890c082417f7d17cc9b3d))

## [2.1.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.0.2...indexer-service-rs-v2.1.0) (2026-04-20)


### Features

* remove v1 escrow ([#1015](https://github.com/graphprotocol/indexer-rs/issues/1015)) ([07069a4](https://github.com/graphprotocol/indexer-rs/commit/07069a4ad12d2d0b3f830965e8f53643f80c5754))


### Bug Fixes

* **config:** several configuration optimizations ([#1014](https://github.com/graphprotocol/indexer-rs/issues/1014)) ([0584738](https://github.com/graphprotocol/indexer-rs/commit/058473875a3e02b1b5c73b4af119afd82e69b14e))

## [2.0.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.0.1...indexer-service-rs-v2.0.2) (2026-04-17)


### Bug Fixes

* empty commit to trigger release pipeline for audit fixes ([#1011](https://github.com/graphprotocol/indexer-rs/issues/1011)) ([bc5f93f](https://github.com/graphprotocol/indexer-rs/commit/bc5f93f23deafea273d0097c008daa3a50a04271))

## [2.0.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v2.0.0...indexer-service-rs-v2.0.1) (2026-03-13)


### Bug Fixes

* status endpoint hardcoded size limit ([#953](https://github.com/graphprotocol/indexer-rs/issues/953)) ([518b681](https://github.com/graphprotocol/indexer-rs/commit/518b68131cdfeb91426c8b2fe6410671f25309d5))

## [2.0.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.8.1...indexer-service-rs-v2.0.0) (2026-02-05)


### ⚠ BREAKING CHANGES

* TAP agent now requires Horizon mode to be enabled. Legacy V1 receipt handling has been removed in favor of exclusive V2 (Horizon) protocol support. The V1 escrow accounts watcher and hybrid migration mode are no longer available.

### Features

* **service:** add /healthz endpoint for dependency health checks ([#925](https://github.com/graphprotocol/indexer-rs/issues/925)) ([9e7b67a](https://github.com/graphprotocol/indexer-rs/commit/9e7b67acdb9c57f562587be5d66ab0a256e2bd11))
* **tap-agent:** use network subgraph for Horizon RAV redemption tracking ([#922](https://github.com/graphprotocol/indexer-rs/issues/922)) ([1aafc9b](https://github.com/graphprotocol/indexer-rs/commit/1aafc9b386f063e8977a12c90f73d88a5777948e))


### Bug Fixes

* **service:** add PayerCheck to validate V2 receipt payer field ([#915](https://github.com/graphprotocol/indexer-rs/issues/915)) ([3ec85ba](https://github.com/graphprotocol/indexer-rs/commit/3ec85ba1fdbf240b10569d8f2243b03e96486f78))


### Miscellaneous Chores

* remove support for legacy v1 receipts ([#929](https://github.com/graphprotocol/indexer-rs/issues/929)) ([262c908](https://github.com/graphprotocol/indexer-rs/commit/262c908b77b7fac3a39faf2854657ba1de284454))

## [1.8.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.8.0...indexer-service-rs-v1.8.1) (2026-01-26)


### Bug Fixes

* Prevent GraphQL query bypass and add service provider validation ([#898](https://github.com/graphprotocol/indexer-rs/issues/898)) ([f18cde8](https://github.com/graphprotocol/indexer-rs/commit/f18cde8ca00cc3572ccf8702fbf8388fd210c982))
* TrustSec audit findings - Low severity batch ([#905](https://github.com/graphprotocol/indexer-rs/issues/905)) ([4e80ec0](https://github.com/graphprotocol/indexer-rs/commit/4e80ec0c6847fdbad6f7f858e1a4c65c2da9f195))
* use direct HTTP forwarding to improve /status endpoint performance ([#886](https://github.com/graphprotocol/indexer-rs/issues/886)) ([1e50825](https://github.com/graphprotocol/indexer-rs/commit/1e50825dffc321c7896b106d96408bc2c9a7fad0))

## [1.8.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.7.1...indexer-service-rs-v1.8.0) (2025-12-04)


### Features

* support multiple operator mnemonics for attestation signing ([#884](https://github.com/graphprotocol/indexer-rs/issues/884)) ([f42fcbc](https://github.com/graphprotocol/indexer-rs/commit/f42fcbcb70f314e7770f87cbcc849f9da747246c))

## [1.7.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.7.0...indexer-service-rs-v1.7.1) (2025-12-02)

## [1.7.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.6.2...indexer-service-rs-v1.7.0) (2025-09-29)


### Features

* **sender_account:** Propagate new subgraph_service_address to receipt layers ([8c8dd2b](https://github.com/graphprotocol/indexer-rs/commit/8c8dd2b2b6849af3923472ad38aa7d9836cb1935))


### Bug Fixes

* **horizon:** use subgraph_service in query for V2 receipts ([8c8dd2b](https://github.com/graphprotocol/indexer-rs/commit/8c8dd2b2b6849af3923472ad38aa7d9836cb1935))

## [1.6.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.6.1...indexer-service-rs-v1.6.2) (2025-08-11)


### Bug Fixes

* trigger tap agent and service releases ([#809](https://github.com/graphprotocol/indexer-rs/issues/809)) ([2da2bd7](https://github.com/graphprotocol/indexer-rs/commit/2da2bd780c35cc5f71fe5aa509ce8378d296570a))

## [1.6.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.6.0...indexer-service-rs-v1.6.1) (2025-07-24)


### Bug Fixes

* trigger release-please after branch cleanup ([#794](https://github.com/graphprotocol/indexer-rs/issues/794)) ([400af6d](https://github.com/graphprotocol/indexer-rs/commit/400af6d4102f23a643f10778f01509f7d1f120dd))

## [1.6.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.7...indexer-service-rs-v1.6.0) (2025-07-02)


### Features

* support horizon ([#752](https://github.com/graphprotocol/indexer-rs/issues/752)) ([e8474bb](https://github.com/graphprotocol/indexer-rs/commit/e8474bb265ecce8d8be9859ae2b2044c6d2224b0))


### Bug Fixes

* **integration-tests:** fund v1 and v2 escrow in test setup ([e8474bb](https://github.com/graphprotocol/indexer-rs/commit/e8474bb265ecce8d8be9859ae2b2044c6d2224b0))

## [1.5.7](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.6...indexer-service-rs-v1.5.7) (2025-05-29)

## [1.5.6](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.5...indexer-service-rs-v1.5.6) (2025-05-28)


### Bug Fixes

* trigger release for recent dependency updates ([#730](https://github.com/graphprotocol/indexer-rs/issues/730)) ([f3ca43f](https://github.com/graphprotocol/indexer-rs/commit/f3ca43f9780f24e8b62c5478ccadfb2f6b10cc00))

## [1.5.5](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.4...indexer-service-rs-v1.5.5) (2025-05-14)


### Bug Fixes

* add libsasl2-2 to images ([#719](https://github.com/graphprotocol/indexer-rs/issues/719)) ([ea168db](https://github.com/graphprotocol/indexer-rs/pull/720/commits/ea168dbe6845845fe0a6598ffcd57f872ef1bdb2))
* **indexer:** propagate database errors back to the caller ([#715](https://github.com/graphprotocol/indexer-rs/issues/715)) ([0e85079](https://github.com/graphprotocol/indexer-rs/commit/0e850794f53457e0fdeb7b9a70a4e1332914d23e))

## [1.5.4](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.3...indexer-service-rs-v1.5.4) (2025-05-09)


### Bug Fixes

* **tap:** fix unused v2 deny list check ([#711](https://github.com/graphprotocol/indexer-rs/issues/711)) ([ab4aaba](https://github.com/graphprotocol/indexer-rs/commit/ab4aaba294c417e94766cdaaac8efda89509b544))

## [1.5.3](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.2...indexer-service-rs-v1.5.3) (2025-04-29)


### Bug Fixes

* update tap, axum, tonic, alloy dependencies: ([#702](https://github.com/graphprotocol/indexer-rs/issues/702)) ([6e49c0c](https://github.com/graphprotocol/indexer-rs/commit/6e49c0ceb61c0a972d36237cfc365dd7af72e9e3))

## [1.5.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.1...indexer-service-rs-v1.5.2) (2025-04-22)


### Bug Fixes

* Temporarily disable Horizon, enhance agent stability and logging ([#691](https://github.com/graphprotocol/indexer-rs/issues/691)) ([175ec75](https://github.com/graphprotocol/indexer-rs/commit/175ec75e5d675eb382a8fa3ced670aa28cdcb577))

## [1.5.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.5.0...indexer-service-rs-v1.5.1) (2025-04-10)


### Bug Fixes

* use the correct eip712 domain for each part of dips ([#667](https://github.com/graphprotocol/indexer-rs/issues/667)) ([ebe950b](https://github.com/graphprotocol/indexer-rs/commit/ebe950b7397a2844117f077df7709786cf3bb404))
* validate dips pricing ([#675](https://github.com/graphprotocol/indexer-rs/issues/675)) ([3d2728d](https://github.com/graphprotocol/indexer-rs/commit/3d2728da9f10a61815cc284ecb0f572d36394aee))

## [1.5.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.4.2...indexer-service-rs-v1.5.0) (2025-03-17)


### Features

* Escrow based signer validation ([#635](https://github.com/graphprotocol/indexer-rs/issues/635)) ([454c925](https://github.com/graphprotocol/indexer-rs/commit/454c925f184fbd8b454ef9aaea86fc53a218fcea))


### Bug Fixes

* skip processing of receipts when there's no receipt for a version ([#653](https://github.com/graphprotocol/indexer-rs/issues/653)) ([811567e](https://github.com/graphprotocol/indexer-rs/commit/811567eb0e227a84afbb9d5c438074b4a6ad03ae))

## [1.4.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.4.1...indexer-service-rs-v1.4.2) (2025-02-12)


### Bug Fixes

* allow responses for free queries with no allocation open ([#622](https://github.com/graphprotocol/indexer-rs/issues/622)) ([bce155e](https://github.com/graphprotocol/indexer-rs/commit/bce155e8515bd4e8a666a42d621a82776727a8cd))

## [1.4.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.4.0...indexer-service-rs-v1.4.1) (2025-01-16)


### Bug Fixes

* invalid serialization of CheckHealthError ([#565](https://github.com/graphprotocol/indexer-rs/issues/565)) ([73fdc95](https://github.com/graphprotocol/indexer-rs/commit/73fdc958aa93d89b8f58f3a93d859236d59ba20e))
* retain headers in attestation middleware ([#577](https://github.com/graphprotocol/indexer-rs/issues/577)) ([0d76f35](https://github.com/graphprotocol/indexer-rs/commit/0d76f35c70b252f0df34d919a43785f3c860dc01))

## [1.4.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.3.2...indexer-service-rs-v1.4.0) (2024-12-18)


### Features

* add graph-indexed header in subgraph query response ([#522](https://github.com/graphprotocol/indexer-rs/issues/522)) ([a0d719f](https://github.com/graphprotocol/indexer-rs/commit/a0d719f1a0834ff5ba99522fadd6b52c079425d3)), closes [#494](https://github.com/graphprotocol/indexer-rs/issues/494)
* add request status code for handler metric ([59eed9f](https://github.com/graphprotocol/indexer-rs/commit/59eed9f347458fdae0798f12e500533c302a9c40))


### Bug Fixes

* error in order for middleware router ([12dc95c](https://github.com/graphprotocol/indexer-rs/commit/12dc95c11fe0b6f8e82bfc7604f8079a5010e414))
* update status code for errors ([4e05c90](https://github.com/graphprotocol/indexer-rs/commit/4e05c90537ffd35656a10a652b2ae5678ed026d8))

## [1.3.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.3.0...indexer-service-rs-v1.3.1) (2024-11-06)


### Bug Fixes

* use request from gateway instead of serde req ([#464](https://github.com/graphprotocol/indexer-rs/issues/464)) ([fdeda9f](https://github.com/graphprotocol/indexer-rs/commit/fdeda9fea996f96e1c0a7bef291a551f426f5591))

## [1.3.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.2.2...indexer-service-rs-v1.3.0) (2024-11-05)


### Features

* add versioning on cli ([#460](https://github.com/graphprotocol/indexer-rs/issues/460)) ([419e7ff](https://github.com/graphprotocol/indexer-rs/commit/419e7ff513fd11294c8523f5dae102a5cbf77f94))

## [1.2.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.1.1...indexer-service-rs-v1.2.0) (2024-10-30)


### Features

* add value check ([#153](https://github.com/graphprotocol/indexer-rs/issues/153)) ([1e4a3cd](https://github.com/graphprotocol/indexer-rs/commit/1e4a3cdd8c18b5356e64285b8082d8abde20d6de))

## [1.1.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.1.0...indexer-service-rs-v1.1.1) (2024-10-09)


### Bug Fixes

* use INFO as default level for logs ([#353](https://github.com/graphprotocol/indexer-rs/issues/353)) ([20b959d](https://github.com/graphprotocol/indexer-rs/commit/20b959d4d2095a0d9b545b8c25be7259ac387f12))

## [1.1.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-service-rs-v1.0.0...indexer-service-rs-v1.1.0) (2024-10-09)


### Features

* Accept config to be through file or env vars ([#352](https://github.com/graphprotocol/indexer-rs/issues/352)) ([9e44ad4](https://github.com/graphprotocol/indexer-rs/commit/9e44ad4fd04477e07dba4776f4a2de8a338f0f61))
* add metrics to service ([#319](https://github.com/graphprotocol/indexer-rs/issues/319)) ([57c89e2](https://github.com/graphprotocol/indexer-rs/commit/57c89e237a57b49214eaf902303e3d89c9d82396))
* **config:** postgres_url or splitten components ([#339](https://github.com/graphprotocol/indexer-rs/issues/339)) ([2b9adcf](https://github.com/graphprotocol/indexer-rs/commit/2b9adcfa2cc3f4bc9024fb3604d0c85104a080d4))
