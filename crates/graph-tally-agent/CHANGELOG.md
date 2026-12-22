# Changelog





## [3.0.1](https://github.com/graphprotocol/indexer-rs/compare/graph-tally-agent-v3.0.0...graph-tally-agent-v3.0.1) (2026-12-22)


### Bug Fixes

* **agent:** retry a sender restart after a failed database read ([#1277](https://github.com/graphprotocol/indexer-rs/issues/1277)) ([5059f2d](https://github.com/graphprotocol/indexer-rs/commit/5059f2d3e41fc46c43899b19013a6a1cd3e258d5))
* **agent:** retry a sender whose account fails to start ([#1284](https://github.com/graphprotocol/indexer-rs/issues/1284)) ([a4cd11d](https://github.com/graphprotocol/indexer-rs/commit/a4cd11de9f7f79d9bdf2cf5795bc156528bf42bc))
* **agent:** stop 3 more database errors panicking the agent ([#1282](https://github.com/graphprotocol/indexer-rs/issues/1282)) ([53bc98f](https://github.com/graphprotocol/indexer-rs/commit/53bc98fdc7af8d29a55f628b39af81a2494728d3))
* **agent:** stop the agent panicking when its database fails ([#1275](https://github.com/graphprotocol/indexer-rs/issues/1275)) ([45be4a1](https://github.com/graphprotocol/indexer-rs/commit/45be4a174a67d0c1af25411af58c79c8b70a8bd3))
* **agent:** stop the agent when it cannot subscribe to receipts ([#1280](https://github.com/graphprotocol/indexer-rs/issues/1280)) ([318035f](https://github.com/graphprotocol/indexer-rs/commit/318035f83620fe36326d3c0abfe13ae930234bdd))

## [3.0.0](https://github.com/graphprotocol/indexer-rs/compare/graph-tally-agent-v2.2.2...graph-tally-agent-v3.0.0) (2026-12-17)


### ⚠ BREAKING CHANGES

* **agent:** release the 2.2.2 breaking changes as 3.0.0 ([#1193](https://github.com/graphprotocol/indexer-rs/issues/1193))

### Bug Fixes

* **agent:** release the 2.2.2 breaking changes as 3.0.0 ([#1193](https://github.com/graphprotocol/indexer-rs/issues/1193)) ([a8604f8](https://github.com/graphprotocol/indexer-rs/commit/a8604f81c5f10a355fe17584ec188ed76baa82fb))

## [2.2.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.2.2...graph-tally-agent-v2.2.2) (2026-12-16)

This is the first release under the graph-tally-agent name. It is not the indexer-tap-agent 2.2.2 further down, and its breaking changes are released again as 3.0.0.


### ⚠ BREAKING CHANGES

* rename tap-agent to graph-tally-agent  ([#1170](https://github.com/graphprotocol/indexer-rs/issues/1170))
* **tap-agent:** use graph-tally crates and the GraphTallyAggregator service ([#1168](https://github.com/graphprotocol/indexer-rs/issues/1168))
* **dips:** config loading is stricter, rejecting zero for the metrics port and size limits ([#1038](https://github.com/graphprotocol/indexer-rs/issues/1038))

### Features

* **dips:** introduce recurring on-chain Direct Indexing Payments ([#1038](https://github.com/graphprotocol/indexer-rs/issues/1038)) ([85b6d86](https://github.com/graphprotocol/indexer-rs/commit/85b6d867786b603aceb5ce74a41d7677c18e4019))
* rename tap-agent to graph-tally-agent  ([#1170](https://github.com/graphprotocol/indexer-rs/issues/1170)) ([199baf9](https://github.com/graphprotocol/indexer-rs/commit/199baf99c18523f22e5eb4553c61701bab57d1eb))
* **tap-agent:** use graph-tally crates and the GraphTallyAggregator service ([#1168](https://github.com/graphprotocol/indexer-rs/issues/1168)) ([605d242](https://github.com/graphprotocol/indexer-rs/commit/605d24206707152d987e690b8819757aa6e4154e))


### Bug Fixes

* **agent:** keep collected final RAVs from being overwritten ([#1183](https://github.com/graphprotocol/indexer-rs/issues/1183)) ([ac0d30d](https://github.com/graphprotocol/indexer-rs/commit/ac0d30d42ac6058679f20897e4af6cf0d00179eb))
* **tap-agent:** accept receipts newer than the last redemption ([#1086](https://github.com/graphprotocol/indexer-rs/issues/1086)) ([8aebbe7](https://github.com/graphprotocol/indexer-rs/commit/8aebbe7a7c13a51c5e281a1c3528dd7521c7552f))
* update prometheus label API usage for prometheus 0.14 ([#1081](https://github.com/graphprotocol/indexer-rs/issues/1081)) ([be6f2be](https://github.com/graphprotocol/indexer-rs/commit/be6f2bed606bbadde419adb82d792e8d899c2860))

## [2.2.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.2.1...indexer-tap-agent-v2.2.2) (2026-11-23)


### Bug Fixes

* ship Debian trixie runtime images ([#1127](https://github.com/graphprotocol/indexer-rs/issues/1127)) ([e1df064](https://github.com/graphprotocol/indexer-rs/commit/e1df064c1657fad811580bd23d2dce43b5aa4161))

## [2.2.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.2.0...indexer-tap-agent-v2.2.1) (2026-07-16)


### Bug Fixes

* stop losing invalid payment receipts on a failed write ([#1047](https://github.com/graphprotocol/indexer-rs/issues/1047)) ([1947b18](https://github.com/graphprotocol/indexer-rs/commit/1947b18c934d3b9de91b734c413fd01c3154f341))
* **tap:** wait for RAV processing to finish before counting receipts ([#1046](https://github.com/graphprotocol/indexer-rs/issues/1046)) ([b8a5b04](https://github.com/graphprotocol/indexer-rs/commit/b8a5b04bda7b448002033880420a7baf23f94bdc))

## [2.2.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.1.0...indexer-tap-agent-v2.2.0) (2026-06-03)


### Features

* advertise DIPs prices via /dips/info endpoint ([#1037](https://github.com/graphprotocol/indexer-rs/issues/1037)) ([6abdf97](https://github.com/graphprotocol/indexer-rs/commit/6abdf97f949a23d91fa890c082417f7d17cc9b3d))


### Performance Improvements

* explicitly cast char(n) types in tap receipts table queries ([#1022](https://github.com/graphprotocol/indexer-rs/issues/1022)) ([e5c6b62](https://github.com/graphprotocol/indexer-rs/commit/e5c6b62bde468602f6b077c931aec9e9b26494d4))

## [2.1.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.0.2...indexer-tap-agent-v2.1.0) (2026-04-20)


### Features

* remove v1 escrow ([#1015](https://github.com/graphprotocol/indexer-rs/issues/1015)) ([07069a4](https://github.com/graphprotocol/indexer-rs/commit/07069a4ad12d2d0b3f830965e8f53643f80c5754))


### Bug Fixes

* **config:** several configuration optimizations ([#1014](https://github.com/graphprotocol/indexer-rs/issues/1014)) ([0584738](https://github.com/graphprotocol/indexer-rs/commit/058473875a3e02b1b5c73b4af119afd82e69b14e))

## [2.0.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.0.1...indexer-tap-agent-v2.0.2) (2026-04-17)


### Bug Fixes

* empty commit to trigger release pipeline for audit fixes ([#1011](https://github.com/graphprotocol/indexer-rs/issues/1011)) ([bc5f93f](https://github.com/graphprotocol/indexer-rs/commit/bc5f93f23deafea273d0097c008daa3a50a04271))

## [2.0.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v2.0.0...indexer-tap-agent-v2.0.1) (2026-03-13)

## [2.0.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.12.4...indexer-tap-agent-v2.0.0) (2026-02-05)


### ⚠ BREAKING CHANGES

* TAP agent now requires Horizon mode to be enabled. Legacy V1 receipt handling has been removed in favor of exclusive V2 (Horizon) protocol support. The V1 escrow accounts watcher and hybrid migration mode are no longer available.

### Features

* **tap-agent:** use network subgraph for Horizon RAV redemption tracking ([#922](https://github.com/graphprotocol/indexer-rs/issues/922)) ([1aafc9b](https://github.com/graphprotocol/indexer-rs/commit/1aafc9b386f063e8977a12c90f73d88a5777948e))


### Bug Fixes

* **tap-agent:** use unique sender ID in metrics cleanup test ([#913](https://github.com/graphprotocol/indexer-rs/issues/913)) ([83219bb](https://github.com/graphprotocol/indexer-rs/commit/83219bb01d4b9f0267f29e64eac6c04f9dff9833))


### Miscellaneous Chores

* remove support for legacy v1 receipts ([#929](https://github.com/graphprotocol/indexer-rs/issues/929)) ([262c908](https://github.com/graphprotocol/indexer-rs/commit/262c908b77b7fac3a39faf2854657ba1de284454))

## [1.12.4](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.12.3...indexer-tap-agent-v1.12.4) (2026-01-26)


### Bug Fixes

* TrustSec audit findings - Low severity batch ([#905](https://github.com/graphprotocol/indexer-rs/issues/905)) ([4e80ec0](https://github.com/graphprotocol/indexer-rs/commit/4e80ec0c6847fdbad6f7f858e1a4c65c2da9f195))

## [1.12.3](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.12.2...indexer-tap-agent-v1.12.3) (2025-12-22)


### Bug Fixes

* **tap-agent:** eagerly initialize metrics at startup ([#888](https://github.com/graphprotocol/indexer-rs/issues/888)) ([a7bef7e](https://github.com/graphprotocol/indexer-rs/commit/a7bef7e4f2e5d95eb7d8683822288fab989ebd25))

## [1.12.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.12.1...indexer-tap-agent-v1.12.2) (2025-12-10)


### Bug Fixes

* reconciliation escrow looks ups must use subgraph service address ([#891](https://github.com/graphprotocol/indexer-rs/issues/891)) ([5a27f7d](https://github.com/graphprotocol/indexer-rs/commit/5a27f7d96f06b4ee17ee6732b0060b3dae5a3408))

## [1.12.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.12.0...indexer-tap-agent-v1.12.1) (2025-12-04)

## [1.12.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.11.0...indexer-tap-agent-v1.12.0) (2025-12-02)


### Features

* add allocation reconciliation ([#882](https://github.com/graphprotocol/indexer-rs/issues/882)) ([f8f8522](https://github.com/graphprotocol/indexer-rs/commit/f8f852204778965e66d92ef53677c27b9c83b829))

## [1.11.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.10.3...indexer-tap-agent-v1.11.0) (2025-09-29)


### Features

* **sender_account:** Propagate new subgraph_service_address to receipt layers ([8c8dd2b](https://github.com/graphprotocol/indexer-rs/commit/8c8dd2b2b6849af3923472ad38aa7d9836cb1935))


### Bug Fixes

* **horizon:** use subgraph_service in query for V2 receipts ([8c8dd2b](https://github.com/graphprotocol/indexer-rs/commit/8c8dd2b2b6849af3923472ad38aa7d9836cb1935))

## [1.10.3](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.10.2...indexer-tap-agent-v1.10.3) (2025-08-11)


### Bug Fixes

* trigger tap agent and service releases ([#809](https://github.com/graphprotocol/indexer-rs/issues/809)) ([2da2bd7](https://github.com/graphprotocol/indexer-rs/commit/2da2bd780c35cc5f71fe5aa509ce8378d296570a))

## [1.10.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.10.1...indexer-tap-agent-v1.10.2) (2025-07-24)


### Bug Fixes

* **tap-agent:** handle padded collection id parsing ([#789](https://github.com/graphprotocol/indexer-rs/issues/789)) ([fc6d112](https://github.com/graphprotocol/indexer-rs/commit/fc6d112cc5f10dacebfc90f6780bbb3cbf5d1adf))
* trigger release-please after branch cleanup ([#794](https://github.com/graphprotocol/indexer-rs/issues/794)) ([400af6d](https://github.com/graphprotocol/indexer-rs/commit/400af6d4102f23a643f10778f01509f7d1f120dd))

## [1.10.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.10.0...indexer-tap-agent-v1.10.1) (2025-07-16)


### Bug Fixes

* **tap-agent:** check horizon is active before checking for escrow ([#776](https://github.com/graphprotocol/indexer-rs/issues/776)) ([e15ea7a](https://github.com/graphprotocol/indexer-rs/commit/e15ea7a65d13bdefe3ab86cd563636a48901b354))

## [1.10.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.7...indexer-tap-agent-v1.10.0) (2025-07-02)


### Features

* support horizon ([#752](https://github.com/graphprotocol/indexer-rs/issues/752)) ([e8474bb](https://github.com/graphprotocol/indexer-rs/commit/e8474bb265ecce8d8be9859ae2b2044c6d2224b0))


### Bug Fixes

* **integration-tests:** fund v1 and v2 escrow in test setup ([e8474bb](https://github.com/graphprotocol/indexer-rs/commit/e8474bb265ecce8d8be9859ae2b2044c6d2224b0))

## [1.9.7](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.6...indexer-tap-agent-v1.9.7) (2025-05-29)

## [1.9.6](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.5...indexer-tap-agent-v1.9.6) (2025-05-28)


### Bug Fixes

* trigger release for recent dependency updates ([#730](https://github.com/graphprotocol/indexer-rs/issues/730)) ([f3ca43f](https://github.com/graphprotocol/indexer-rs/commit/f3ca43f9780f24e8b62c5478ccadfb2f6b10cc00))

## [1.9.5](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.4...indexer-tap-agent-v1.9.5) (2025-05-14)


### Bug Fixes

* add libsasl2-2 to images ([#719](https://github.com/graphprotocol/indexer-rs/issues/719)) ([ea168db](https://github.com/graphprotocol/indexer-rs/pull/720/commits/ea168dbe6845845fe0a6598ffcd57f872ef1bdb2))

## [1.9.4](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.3...indexer-tap-agent-v1.9.4) (2025-04-29)


### Features

* improve sender allocation logging ([#703](https://github.com/graphprotocol/indexer-rs/issues/703)) ([b9fc3ba](https://github.com/graphprotocol/indexer-rs/commit/b9fc3ba2335631654872d2b6b4341973ab1f617d))


### Bug Fixes

* update tap, axum, tonic, alloy dependencies: ([#702](https://github.com/graphprotocol/indexer-rs/issues/702)) ([6e49c0c](https://github.com/graphprotocol/indexer-rs/commit/6e49c0ceb61c0a972d36237cfc365dd7af72e9e3))

## [1.9.3](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.2...indexer-tap-agent-v1.9.3) (2025-04-22)


### Bug Fixes

* Temporarily disable Horizon, enhance agent stability and logging ([#691](https://github.com/graphprotocol/indexer-rs/issues/691)) ([175ec75](https://github.com/graphprotocol/indexer-rs/commit/175ec75e5d675eb382a8fa3ced670aa28cdcb577))

## [1.9.2](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.1...indexer-tap-agent-v1.9.2) (2025-04-10)


### Bug Fixes

* **config:** add missing config field ([26a6f56](https://github.com/graphprotocol/indexer-rs/commit/26a6f5680a6bfefb9ae82e3d08c2562179780a10))

## [1.9.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.9.0...indexer-tap-agent-v1.9.1) (2025-02-13)


### Bug Fixes

* send allocation creation message to correct sender account ([387d660](https://github.com/graphprotocol/indexer-rs/commit/387d660a7a9a4f2a669762408f872e36251a3855))

## [1.9.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.8.0...indexer-tap-agent-v1.9.0) (2025-02-12)


### Features

* add escape hatch to trusted senders ([#621](https://github.com/graphprotocol/indexer-rs/issues/621)) ([bdc40ef](https://github.com/graphprotocol/indexer-rs/commit/bdc40ef33ee0b9b063ca8eeaa5374ef6f4779626))
* add option to avoid denying senders ([#607](https://github.com/graphprotocol/indexer-rs/issues/607)) ([d0731e3](https://github.com/graphprotocol/indexer-rs/commit/d0731e3bf2e36f587e9318be9028897a0a35cda4))


### Performance Improvements

* speed up startup setup queries ([#625](https://github.com/graphprotocol/indexer-rs/issues/625)) ([c5b115e](https://github.com/graphprotocol/indexer-rs/commit/c5b115e997a71582dad7d75c4c954cece225fdaa))

## [1.8.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.7.4...indexer-tap-agent-v1.8.0) (2025-01-29)


### Features

* grpc client for tap aggregator ([#583](https://github.com/graphprotocol/indexer-rs/issues/583)) ([c3ede8f](https://github.com/graphprotocol/indexer-rs/commit/c3ede8f8bfe1820dd0bdc8876af083a8971d39ff))

## [1.7.4](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.7.3...indexer-tap-agent-v1.7.4) (2024-12-18)


### Bug Fixes

* add receipts timeout config ([#537](https://github.com/graphprotocol/indexer-rs/issues/537)) ([2438895](https://github.com/graphprotocol/indexer-rs/commit/243889570d2a2146816a23dab3bfe39e79e5e010))
* shutdown tap-agent if db connection lost ([#520](https://github.com/graphprotocol/indexer-rs/issues/520)) ([16b42e2](https://github.com/graphprotocol/indexer-rs/commit/16b42e2c41d9c0bbe5d6e187eea49c79cdeac8d9))
* start listening to messages after start up ([#518](https://github.com/graphprotocol/indexer-rs/issues/518)) ([7e5d280](https://github.com/graphprotocol/indexer-rs/commit/7e5d28085402fdd9110ab61e4fc4b6d767ab9fff))

## [1.7.3](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.7.2...indexer-tap-agent-v1.7.3) (2024-11-13)


### Bug Fixes

* remove escrow adapter check ([#483](https://github.com/graphprotocol/indexer-rs/issues/483)) ([1faa61e](https://github.com/graphprotocol/indexer-rs/commit/1faa61e3432cf94771f29ab0872572eeb8aabd06))

## [1.7.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.6.0...indexer-tap-agent-v1.7.0) (2024-11-05)


### Features

* add versioning on cli ([#460](https://github.com/graphprotocol/indexer-rs/issues/460)) ([419e7ff](https://github.com/graphprotocol/indexer-rs/commit/419e7ff513fd11294c8523f5dae102a5cbf77f94))

## [1.6.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.5.0...indexer-tap-agent-v1.6.0) (2024-11-04)


### Features

* calculate unnagregated fees even if the rav fails ([#442](https://github.com/graphprotocol/indexer-rs/issues/442)) ([3ae39c0](https://github.com/graphprotocol/indexer-rs/commit/3ae39c0b91d9798a2260736358ee3ef45d6944b9))


### Bug Fixes

* change buffered to buffered_unordened for faster collecting ([#457](https://github.com/graphprotocol/indexer-rs/issues/457)) ([7bf77c5](https://github.com/graphprotocol/indexer-rs/commit/7bf77c574ba9316d647aad5877f91db45b142c43))

## [1.5.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.4.1...indexer-tap-agent-v1.5.0) (2024-11-01)


### Features

* add sender fee tracker metric ([f4fb366](https://github.com/graphprotocol/indexer-rs/commit/f4fb36610a438a8c9e1ee73da44c369f247843d1))


### Bug Fixes

* recalculate all allocations ([09993b7](https://github.com/graphprotocol/indexer-rs/commit/09993b748ded427f485b6979a5ce342299d84dba))
* use requesting value in global ([1ea3afa](https://github.com/graphprotocol/indexer-rs/commit/1ea3afae44800d467d27c8474612580f1ca2bee0))

## [1.4.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.4.0...indexer-tap-agent-v1.4.1) (2024-10-30)


### Bug Fixes

* check subgraph before closing allocations ([#435](https://github.com/graphprotocol/indexer-rs/issues/435)) ([a3cc07e](https://github.com/graphprotocol/indexer-rs/commit/a3cc07e72d2e6a8440788c96ff005ea566eac751))

## [1.4.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.3.0...indexer-tap-agent-v1.4.0) (2024-10-30)


### Features

* add value check ([#153](https://github.com/graphprotocol/indexer-rs/issues/153)) ([1e4a3cd](https://github.com/graphprotocol/indexer-rs/commit/1e4a3cdd8c18b5356e64285b8082d8abde20d6de))


### Bug Fixes

* initialize allocations monitor ([#428](https://github.com/graphprotocol/indexer-rs/issues/428)) ([f0c7d03](https://github.com/graphprotocol/indexer-rs/commit/f0c7d0367abf8a833f1824264780df50ad6a3c52))
* refresh database before closing allocation ([#411](https://github.com/graphprotocol/indexer-rs/issues/411)) ([edc1d2c](https://github.com/graphprotocol/indexer-rs/commit/edc1d2c733ca7a9ac57656066cf3f701ac76df4f))


### Performance Improvements

* create allocations in parallel ([#431](https://github.com/graphprotocol/indexer-rs/issues/431)) ([a0ed7b2](https://github.com/graphprotocol/indexer-rs/commit/a0ed7b25355c4655805b686f369f379799f64718))

## [1.3.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.2.1...indexer-tap-agent-v1.3.0) (2024-10-23)


### Features

* add counter trigger for rav request ([#384](https://github.com/graphprotocol/indexer-rs/issues/384)) ([06644c5](https://github.com/graphprotocol/indexer-rs/commit/06644c5ad934db816725fb5e95bed9ab3c98d536))


### Bug Fixes

* add backoff if could not find heaviest allocation ([#397](https://github.com/graphprotocol/indexer-rs/issues/397)) ([f9b64f3](https://github.com/graphprotocol/indexer-rs/commit/f9b64f39f5d57fd520d83cf4ded1f20d29a349db))
* limit the max concurrent rav requests ([#396](https://github.com/graphprotocol/indexer-rs/issues/396)) ([b4c876d](https://github.com/graphprotocol/indexer-rs/commit/b4c876d42432119b70b7c445155444ea1a9e3ba0))

## [1.2.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.2.0...indexer-tap-agent-v1.2.1) (2024-10-18)


### Bug Fixes

* calculate unaggregate receipts up to last_id ([#385](https://github.com/graphprotocol/indexer-rs/issues/385)) ([76873f9](https://github.com/graphprotocol/indexer-rs/commit/76873f95f35fe636759f47763cec27ddc6f23f31))

## [1.2.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.1.1...indexer-tap-agent-v1.2.0) (2024-10-17)


### Features

* Move backoff to to the tracker to remove errors ([#377](https://github.com/graphprotocol/indexer-rs/issues/377)) ([1bde9b4](https://github.com/graphprotocol/indexer-rs/commit/1bde9b4e660ecd175bff427fac06e04f3985a8f8))


### Performance Improvements

* trigger rav request concurrently ([#381](https://github.com/graphprotocol/indexer-rs/issues/381)) ([bb7b7c6](https://github.com/graphprotocol/indexer-rs/commit/bb7b7c678cdc20bab805c3eacfd4aedf99a868b5))
* use latest_rav to recalculate fees ([#379](https://github.com/graphprotocol/indexer-rs/issues/379)) ([7a45c26](https://github.com/graphprotocol/indexer-rs/commit/7a45c260c4d4961171bb67db938d446cbe5d891c))

## [1.1.1](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.1.0...indexer-tap-agent-v1.1.1) (2024-10-09)


### Bug Fixes

* use INFO as default level for logs ([#353](https://github.com/graphprotocol/indexer-rs/issues/353)) ([20b959d](https://github.com/graphprotocol/indexer-rs/commit/20b959d4d2095a0d9b545b8c25be7259ac387f12))

## [1.1.0](https://github.com/graphprotocol/indexer-rs/compare/indexer-tap-agent-v1.0.0...indexer-tap-agent-v1.1.0) (2024-10-09)


### Features

* Accept config to be through file or env vars ([#352](https://github.com/graphprotocol/indexer-rs/issues/352)) ([9e44ad4](https://github.com/graphprotocol/indexer-rs/commit/9e44ad4fd04477e07dba4776f4a2de8a338f0f61))
* Add a warning in case senders are undenied manually from db ([#346](https://github.com/graphprotocol/indexer-rs/issues/346)) ([00af506](https://github.com/graphprotocol/indexer-rs/commit/00af5068486c23d0aa4eddc59a18da0335955e8c))
* add tracker for buffer unaggregated fees ([#324](https://github.com/graphprotocol/indexer-rs/issues/324)) ([676a437](https://github.com/graphprotocol/indexer-rs/commit/676a4374e2f27b3a0225c6316360c4366776fdae))
* **config:** postgres_url or splitten components ([#339](https://github.com/graphprotocol/indexer-rs/issues/339)) ([2b9adcf](https://github.com/graphprotocol/indexer-rs/commit/2b9adcfa2cc3f4bc9024fb3604d0c85104a080d4))


### Bug Fixes

* Add more information if rav request is timing out ([#325](https://github.com/graphprotocol/indexer-rs/issues/325)) ([5edf6cf](https://github.com/graphprotocol/indexer-rs/commit/5edf6cfa31900fd3b99ff9a7e586501d7a6a281c))
* Store receipt error into db ([#322](https://github.com/graphprotocol/indexer-rs/issues/322)) ([212e06a](https://github.com/graphprotocol/indexer-rs/commit/212e06a606691dd47635d2b6643b706dd1f958e7))
* **tap-agent:** bulk insert of failed receipts ([#329](https://github.com/graphprotocol/indexer-rs/issues/329)) ([f65d95c](https://github.com/graphprotocol/indexer-rs/commit/f65d95c3122a87d6a06837efe5f46a53ab8f731f))
* Use dashboard metric for Rav trigger ([#317](https://github.com/graphprotocol/indexer-rs/issues/317)) ([c693f0e](https://github.com/graphprotocol/indexer-rs/commit/c693f0ebe36a0f5dce8f46fd974eef1a5924c3c6))
