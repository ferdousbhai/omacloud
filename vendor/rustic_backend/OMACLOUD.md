# Vendored rustic_backend

crates.io rustic_backend 0.7.0, with its OpenDAL service selection moved
from unconditional dependency features into `full-services`, and OpenDAL's
`layers-throttle` moved into `throttle` (Omacloud throttles in `throttle.rs`,
so `governor` and its duplicate `rand` stay out of the build). Three source
changes, marked `Omacloud:` in `src/opendal.rs`: creating a repository on
Dropbox or S3 skips making the 256 `data/` subfolders (Dropbox rate-limits
256 folders made at once and creates them on upload; S3 prefixes need no
empty directory markers); and
every request has a deadline (OpenDAL's `TimeoutLayer`, under the retries),
since its HTTP client has none and a request on a dead connection otherwise
waits forever; and every operator uses the HTTP client Omacloud gives it
(`use_http_transport`: `omacloud_core::net`, which gives up a connection not
made in ten seconds and fails at once for storage out of reach). Omacloud
selects S3 and Dropbox through its own OpenDAL dependency.

Drop this copy when upstream allows callers to select storage services.
