# The builds' shared compile cache (sccache, in Garage; aviary-deploy
# by-hand/w10/drone-ha/compile-cache.sh). Source it before cargo, in a step
# with the Secret compile-cache mounted at /secrets/compile-cache:
#   . ci/compile-cache.sh
# A cache that cannot be reached never fails a build: it just compiles.
# Pull requests read and write their own prefix, so a PR's build never puts
# anything in what main's and the tags' builds use.
compile_cache() {
  v=v0.20.1 sum=c9f6c5a3ae84d9da0956b28c357a365827bda33f3383647fc0b67484c74a5ea9
  d=$(mktemp -d)
  f=sccache-$v-x86_64-unknown-linux-musl
  [ -r /secrets/compile-cache/id ] || { echo "compile cache: no key here, going on without"; return 0; }
  curl -sfL --retry 2 -m 60 -o "$d/s.tgz" "https://github.com/mozilla/sccache/releases/download/$v/$f.tar.gz" &&
    echo "$sum  $d/s.tgz" | sha256sum -c --quiet - && tar -xzf "$d/s.tgz" -C "$d" --strip-components=1 "$f/sccache" ||
    { echo "compile cache: could not fetch sccache, going on without"; return 0; }
  export AWS_ACCESS_KEY_ID="$(cat /secrets/compile-cache/id)" AWS_SECRET_ACCESS_KEY="$(cat /secrets/compile-cache/secret)"
  export SCCACHE_BUCKET=compile-cache SCCACHE_REGION=garage SCCACHE_S3_USE_SSL=false
  export SCCACHE_ENDPOINT=http://garage.aviary-garage.svc.cluster.local:3900 SCCACHE_IGNORE_SERVER_IO_ERROR=1
  case "${DRONE_BUILD_EVENT:-}" in pull_request) side=pr ;; *) side=main ;; esac
  export SCCACHE_S3_KEY_PREFIX="${DRONE_REPO_NAME:-local}/$side"
  export CARGO_INCREMENTAL=0
  if "$d/sccache" --start-server >/dev/null 2>&1; then export RUSTC_WRAPPER="$d/sccache"; echo "compile cache: on ($SCCACHE_S3_KEY_PREFIX)"
  else echo "compile cache: Garage does not answer, going on without"; fi
}
compile_cache
