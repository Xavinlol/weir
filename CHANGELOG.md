## [0.2.4](https://github.com/Xavinlol/weir/compare/v0.2.3...v0.2.4) (2026-11-28)


### Bug Fixes

* **auth:** decode bot ids regardless of base64 padding ([3953428](https://github.com/Xavinlol/weir/commit/39534283591cb66e5d7815dd5caeb851dcaece81))
* **auth:** key bearer tokens by token hash ([81fa89b](https://github.com/Xavinlol/weir/commit/81fa89bc2be0dd2bd93bdc0c5cc3ae2b6f9830ce))
* **metrics:** collapse invite and template codes in route labels ([b1c5d59](https://github.com/Xavinlol/weir/commit/b1c5d59191d213965eb321904e3dfaedd9059d48))
* **proxy:** honor retry-after on upstream 429s ([6960290](https://github.com/Xavinlol/weir/commit/69602900aea7ae75d6a8882d3ab7524b68343dde))
* **proxy:** redact tokens and credentials in logs ([c4a9e9a](https://github.com/Xavinlol/weir/commit/c4a9e9a3401300ff7cf2187f5f4d221b4a78dbce))
* **ratelimit:** keep disabled tokens across cleanup ([7ce4d47](https://github.com/Xavinlol/weir/commit/7ce4d47ae4abc3e767e20745e9cc76166bc7f57b))
* **ratelimit:** let concurrent updates win over refill ([e42c2f0](https://github.com/Xavinlol/weir/commit/e42c2f0c4c489b19c267cfcd24dfd88898919e0d))
* **ratelimit:** limit webhook 404 health to webhook routes ([7ac51a6](https://github.com/Xavinlol/weir/commit/7ac51a63717138d69fb6782d07ee689be4f25140))
* **ratelimit:** only disable tokens on 401 ([f6349e7](https://github.com/Xavinlol/weir/commit/f6349e772c72bab7301caea5b412c44c8fcee227))
* **ratelimit:** wake queued requests on bucket reset ([1ef209e](https://github.com/Xavinlol/weir/commit/1ef209eeb97745de8aa787aaf5834edaf966fe3e))



## [0.2.3](https://github.com/Xavinlol/weir/compare/v0.2.1...v0.2.3) (2026-11-08)


### Bug Fixes

* build on rust 1.99 ([e6c0cb9](https://github.com/Xavinlol/weir/commit/e6c0cb92f7a668f06b0eb2d96cf7d516d1e48369))
* **ratelimit:** evict learned routes with their bucket ([3235a70](https://github.com/Xavinlol/weir/commit/3235a70ac10125c3073003891d5da2daa117f350))
* **ratelimit:** exempt interaction followups from the global limit ([5bcd25f](https://github.com/Xavinlol/weir/commit/5bcd25f37e5ac48e5629233dc3f8b3c3b893085b))



## [0.2.1](https://github.com/Xavinlol/weir/compare/v0.2.0...v0.2.1) (2026-08-03)


### Bug Fixes

* **proxy:** add via header to proxy-generated 429s ([1433a1b](https://github.com/Xavinlol/weir/commit/1433a1b23985f4f3aecececd6d8ed9143d5f372a))
* **ratelimit:** scope webhook buckets per token ([936e5a2](https://github.com/Xavinlol/weir/commit/936e5a2eacca3485b01e9155eba1d76eceb6d4c6))
* **ratelimit:** stop throttling interaction endpoints ([08c05f9](https://github.com/Xavinlol/weir/commit/08c05f98cbd0297b9a3addcf4cc2f944496028c6))



# [0.2.0](https://github.com/Xavinlol/weir/compare/v0.1.12...v0.2.0) (2026-07-27)


### Features

* **ratelimit:** redis backed distributed mode ([aeef5f6](https://github.com/Xavinlol/weir/commit/aeef5f68e072af0302d18579f640a10d092c040f))



## [0.1.12](https://github.com/Xavinlol/weir/compare/v0.1.11...v0.1.12) (2026-04-22)


### Bug Fixes

* **ratelimit:** self-heal drained bucket when no update arrives ([#15](https://github.com/Xavinlol/weir/issues/15)) ([b0a84a6](https://github.com/Xavinlol/weir/commit/b0a84a676ae03d349f32c613fa19bf1298b26aea))



