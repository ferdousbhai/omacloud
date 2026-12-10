# Vendored rustic_backend

crates.io rustic_backend 0.7.0, with its OpenDAL service selection moved
from unconditional dependency features into `full-services`, and OpenDAL's
`layers-throttle` moved into `throttle` (Omacloud throttles in `throttle.rs`,
so `governor` and its duplicate `rand` stay out of the build). Two source
changes, marked `Omacloud:` in `src/opendal.rs`: creating a repository on
Dropbox skips making the 256 `data/` subfolders, which Dropbox rate-limits
when made at once and makes anyway when a file is uploaded into them; and
every request has a deadline (OpenDAL's `TimeoutLayer`, under the retries),
since its HTTP client has none and a request on a dead connection otherwise
waits forever. Omacloud selects S3 and Dropbox through its own OpenDAL
dependency.

Drop this copy when upstream allows callers to select storage services.
