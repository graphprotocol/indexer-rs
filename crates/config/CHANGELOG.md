# Changelog

## [3.0.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v3.0.0...indexer-config-v3.0.1) (2026-12-22)


### Bug Fixes

* **service:** cap graph-node reply size on paid queries ([#1276](https://github.com/graphprotocol/indexer-rs/issues/1276)) ([c47a20c](https://github.com/graphprotocol/indexer-rs/commit/c47a20cd76e4a0e3d3d9385e10d70748a4fc6897))
* **service:** cap reply size on status, health and network ([#1283](https://github.com/graphprotocol/indexer-rs/issues/1283)) ([da7da72](https://github.com/graphprotocol/indexer-rs/commit/da7da72f88c80ad10843a0a246875ec03d3e3392))

## [3.0.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v2.2.2...indexer-config-v3.0.0) (2026-12-16)


### ⚠ BREAKING CHANGES

* rename tap-agent to graph-tally-agent  ([#1170](https://github.com/graphprotocol/indexer-rs/issues/1170))
* **dips:** the DIPs migration deletes the old indexing_agreements table, and config loading is stricter for everyone, rejecting zero for the metrics port and size limits.

### Features

* **dips:** introduce recurring on-chain Direct Indexing Payments ([#1038](https://github.com/graphprotocol/indexer-rs/issues/1038)) ([85b6d86](https://github.com/graphprotocol/indexer-rs/commit/85b6d867786b603aceb5ce74a41d7677c18e4019))
* rename tap-agent to graph-tally-agent  ([#1170](https://github.com/graphprotocol/indexer-rs/issues/1170)) ([199baf9](https://github.com/graphprotocol/indexer-rs/commit/199baf99c18523f22e5eb4553c61701bab57d1eb))
* **service:** let DIPs read callers from trusted proxies ([#1166](https://github.com/graphprotocol/indexer-rs/issues/1166)) ([a9a13eb](https://github.com/graphprotocol/indexer-rs/commit/a9a13ebed9ca7a7c89f68ce6e4587a339ceb1e28))


### Bug Fixes

* **config:** stop non-UTF-8 env variables crashing the agent ([#1173](https://github.com/graphprotocol/indexer-rs/issues/1173)) ([6d9eaff](https://github.com/graphprotocol/indexer-rs/commit/6d9eaffbfc0f0250955c73056b2c1759ec350a4c))
* **dips:** check for revoked senders every 5 minutes, not daily ([#1158](https://github.com/graphprotocol/indexer-rs/issues/1158)) ([e19cc77](https://github.com/graphprotocol/indexer-rs/commit/e19cc77f64fdc7b3686d41ec85685fc7dd8ff40b))
* **dips:** stop unknown senders from triggering subgraph reads ([#1160](https://github.com/graphprotocol/indexer-rs/issues/1160)) ([6f94cc5](https://github.com/graphprotocol/indexer-rs/commit/6f94cc54c49bd9bf707a1066f9601863b9da9f36))
* **service:** stop huge request bodies exhausting memory ([#1174](https://github.com/graphprotocol/indexer-rs/issues/1174)) ([bb50e04](https://github.com/graphprotocol/indexer-rs/commit/bb50e048e0f7fa6b27172a748bb0d28b9fa4b3e8))

## [2.2.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v2.2.0...indexer-config-v2.2.2) (2026-11-23)


### Bug Fixes

* ship Debian trixie runtime images ([#1127](https://github.com/graphprotocol/indexer-rs/issues/1127)) ([e1df064](https://github.com/graphprotocol/indexer-rs/commit/e1df064c1657fad811580bd23d2dce43b5aa4161))

## [2.2.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v2.1.0...indexer-config-v2.2.0) (2026-06-03)


### Features

* advertise DIPs prices via /dips/info endpoint ([#1037](https://github.com/graphprotocol/indexer-rs/issues/1037)) ([6abdf97](https://github.com/graphprotocol/indexer-rs/commit/6abdf97f949a23d91fa890c082417f7d17cc9b3d))

## [2.1.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v2.0.2...indexer-config-v2.1.0) (2026-04-20)


### Features

* remove v1 escrow ([#1015](https://github.com/graphprotocol/indexer-rs/issues/1015)) ([07069a4](https://github.com/graphprotocol/indexer-rs/commit/07069a4ad12d2d0b3f830965e8f53643f80c5754))


### Bug Fixes

* **config:** several configuration optimizations ([#1014](https://github.com/graphprotocol/indexer-rs/issues/1014)) ([0584738](https://github.com/graphprotocol/indexer-rs/commit/058473875a3e02b1b5c73b4af119afd82e69b14e))

## [2.0.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v2.0.1...indexer-config-v2.0.2) (2026-04-17)


### Bug Fixes

* empty commit to trigger release pipeline for audit fixes ([#1011](https://github.com/graphprotocol/indexer-rs/issues/1011)) ([bc5f93f](https://github.com/graphprotocol/indexer-rs/commit/bc5f93f23deafea273d0097c008daa3a50a04271))

## [2.0.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v2.0.0...indexer-config-v2.0.1) (2026-03-13)


### Bug Fixes

* status endpoint hardcoded size limit ([#953](https://github.com/graphprotocol/indexer-rs/issues/953)) ([518b681](https://github.com/graphprotocol/indexer-rs/commit/518b68131cdfeb91426c8b2fe6410671f25309d5))

## [2.0.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.8.1...indexer-config-v2.0.0) (2026-02-05)


### ⚠ BREAKING CHANGES

* TAP agent now requires Horizon mode to be enabled. Legacy V1 receipt handling has been removed in favor of exclusive V2 (Horizon) protocol support. The V1 escrow accounts watcher and hybrid migration mode are no longer available.

### Miscellaneous Chores

* remove support for legacy v1 receipts ([#929](https://github.com/graphprotocol/indexer-rs/issues/929)) ([262c908](https://github.com/graphprotocol/indexer-rs/commit/262c908b77b7fac3a39faf2854657ba1de284454))

## [1.8.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.8.0...indexer-config-v1.8.1) (2026-01-26)


### Bug Fixes

* TrustSec audit findings - Low severity batch ([#905](https://github.com/graphprotocol/indexer-rs/issues/905)) ([4e80ec0](https://github.com/graphprotocol/indexer-rs/commit/4e80ec0c6847fdbad6f7f858e1a4c65c2da9f195))

## [1.8.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.7.0...indexer-config-v1.8.0) (2025-12-04)


### Features

* support multiple operator mnemonics for attestation signing ([#884](https://github.com/graphprotocol/indexer-rs/issues/884)) ([f42fcbc](https://github.com/graphprotocol/indexer-rs/commit/f42fcbcb70f314e7770f87cbcc849f9da747246c))

## [1.7.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.6.0...indexer-config-v1.7.0) (2025-12-02)


### Features

* add allocation reconciliation ([#882](https://github.com/graphprotocol/indexer-rs/issues/882)) ([f8f8522](https://github.com/graphprotocol/indexer-rs/commit/f8f852204778965e66d92ef53677c27b9c83b829))

## [1.6.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.5.2...indexer-config-v1.6.0) (2025-09-29)


### Features

* **sender_account:** Propagate new subgraph_service_address to receipt layers ([8c8dd2b](https://github.com/graphprotocol/indexer-rs/commit/8c8dd2b2b6849af3923472ad38aa7d9836cb1935))


### Bug Fixes

* **horizon:** use subgraph_service in query for V2 receipts ([8c8dd2b](https://github.com/graphprotocol/indexer-rs/commit/8c8dd2b2b6849af3923472ad38aa7d9836cb1935))

## [1.5.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.5.1...indexer-config-v1.5.2) (2025-08-11)


### Bug Fixes

* trigger tap agent and service releases ([#809](https://github.com/graphprotocol/indexer-rs/issues/809)) ([2da2bd7](https://github.com/graphprotocol/indexer-rs/commit/2da2bd780c35cc5f71fe5aa509ce8378d296570a))

## [1.5.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.5.0...indexer-config-v1.5.1) (2025-07-24)


### Bug Fixes

* trigger release-please after branch cleanup ([#794](https://github.com/graphprotocol/indexer-rs/issues/794)) ([400af6d](https://github.com/graphprotocol/indexer-rs/commit/400af6d4102f23a643f10778f01509f7d1f120dd))

## [1.5.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.4.0...indexer-config-v1.5.0) (2025-07-02)


### Features

* support horizon ([#752](https://github.com/graphprotocol/indexer-rs/issues/752)) ([e8474bb](https://github.com/graphprotocol/indexer-rs/commit/e8474bb265ecce8d8be9859ae2b2044c6d2224b0))


### Bug Fixes

* **integration-tests:** fund v1 and v2 escrow in test setup ([e8474bb](https://github.com/graphprotocol/indexer-rs/commit/e8474bb265ecce8d8be9859ae2b2044c6d2224b0))

## [1.4.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.3.2...indexer-config-v1.4.0) (2025-05-29)


### Features

* add tap sender aggregator endpoints to default config ([#732](https://github.com/graphprotocol/indexer-rs/issues/732)) ([afc50dc](https://github.com/graphprotocol/indexer-rs/commit/afc50dca4fc997482e4e0fd42727171a177a43a2))

## [1.3.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.3.1...indexer-config-v1.3.2) (2025-05-28)


### Bug Fixes

* trigger release for recent dependency updates ([#730](https://github.com/graphprotocol/indexer-rs/issues/730)) ([f3ca43f](https://github.com/graphprotocol/indexer-rs/commit/f3ca43f9780f24e8b62c5478ccadfb2f6b10cc00))

## [1.3.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.3.0...indexer-config-v1.3.1) (2025-04-10)


### Bug Fixes

* **config:** add missing config field ([26a6f56](https://github.com/graphprotocol/indexer-rs/commit/26a6f5680a6bfefb9ae82e3d08c2562179780a10))
* validate dips pricing ([#675](https://github.com/graphprotocol/indexer-rs/issues/675)) ([3d2728d](https://github.com/graphprotocol/indexer-rs/commit/3d2728da9f10a61815cc284ecb0f572d36394aee))

## [1.3.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.2.2...indexer-config-v1.3.0) (2025-02-12)


### Features

* add escape hatch to trusted senders ([#621](https://github.com/graphprotocol/indexer-rs/issues/621)) ([bdc40ef](https://github.com/graphprotocol/indexer-rs/commit/bdc40ef33ee0b9b063ca8eeaa5374ef6f4779626))
* add option to avoid denying senders ([#607](https://github.com/graphprotocol/indexer-rs/issues/607)) ([d0731e3](https://github.com/graphprotocol/indexer-rs/commit/d0731e3bf2e36f587e9318be9028897a0a35cda4))

## [1.2.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.2.1...indexer-config-v1.2.2) (2024-12-18)


### Bug Fixes

* add receipts timeout config ([#537](https://github.com/graphprotocol/indexer-rs/issues/537)) ([2438895](https://github.com/graphprotocol/indexer-rs/commit/243889570d2a2146816a23dab3bfe39e79e5e010))

## [1.2.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.2.0...indexer-config-v1.2.1) (2024-11-08)


### Bug Fixes

* ignore empty environment variables strings ([#473](https://github.com/graphprotocol/indexer-rs/issues/473)) ([1bc3c4e](https://github.com/graphprotocol/indexer-rs/commit/1bc3c4e96584ef8977a133e03530cdcb801d2270))

## [1.2.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.1.0...indexer-config-v1.2.0) (2024-10-09)


### Features

* shared env prefix for service and tap ([#356](https://github.com/graphprotocol/indexer-rs/issues/356)) ([5ff0550](https://github.com/graphprotocol/indexer-rs/commit/5ff05500d86d04a4cbe53fe3c724404585e7647a))

## [1.1.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-config-v1.0.0...indexer-config-v1.1.0) (2024-10-09)


### Features

* Accept config to be through file or env vars ([#352](https://github.com/graphprotocol/indexer-rs/issues/352)) ([9e44ad4](https://github.com/graphprotocol/indexer-rs/commit/9e44ad4fd04477e07dba4776f4a2de8a338f0f61))
* **config:** postgres_url or splitten components ([#339](https://github.com/graphprotocol/indexer-rs/issues/339)) ([2b9adcf](https://github.com/graphprotocol/indexer-rs/commit/2b9adcfa2cc3f4bc9024fb3604d0c85104a080d4))
* **config:** use env vars in config files ([#344](https://github.com/graphprotocol/indexer-rs/issues/344)) ([1db3adb](https://github.com/graphprotocol/indexer-rs/commit/1db3adb12325ffd75bc031fa6299031357eeb60a))


### Bug Fixes

* Add max_willing_to_lose default value ([#315](https://github.com/graphprotocol/indexer-rs/issues/315)) ([33f449a](https://github.com/graphprotocol/indexer-rs/commit/33f449acf55470e5bfe9713d8dcd424f79a7b702))
* add warn where trigger_value is below 0.1 grt ([#340](https://github.com/graphprotocol/indexer-rs/issues/340)) ([203e1ec](https://github.com/graphprotocol/indexer-rs/commit/203e1ec1f244467d944f8f0a02a653c05bf6105d))
