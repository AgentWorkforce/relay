#!/usr/bin/env bash
# The relay node's tests as CI runs them, in two halves that run as separate
# jobs so neither waits on the other's compile:
#
#   ci-test.sh unit [cargo feature flags]   the library's unit tests
#   ci-test.sh rest [cargo feature flags]   binaries, integration tests and
#                                           doc tests, and the examples built
#
# Together they cover exactly what `cargo test` runs.
set -euo pipefail

mode="${1:?usage: ci-test.sh unit|rest [cargo feature flags]}"
shift
features=("$@")

# One module of unit tests waits out real register timeouts: over a minute of
# sleeping that held up the end of the run. It runs beside the others.
slow_tests='relay::spawn::tests::unanswered_register::'

# Tests read and write under HOME; give them an empty one so a runner's own
# agent configuration (or a Cloud sign-in) never leaks in. Keep the toolchain
# where it was installed before hiding HOME.
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
temp="${RUNNER_TEMP:-$(mktemp -d)}"
export HOME="$temp/relay-node-home"
mkdir -p "$HOME"

# Report presence only, never certificate paths or environment values.
trust_override=false
for name in SSL_CERT_FILE SSL_CERT_DIR; do
  if [ -n "${!name:-}" ]; then
    echo "$name=present"
    trust_override=true
  else
    echo "$name=absent"
  fi
done
if [ "$trust_override" = true ]; then
  echo "::error::The isolated test process inherited a file trust override. Its value has not been printed or changed."
  exit 1
fi

# Cargo's Linux libgit2 initialization probes OpenSSL root paths and injects
# SSL_CERT_* into test children even when this shell is clean. Clean only
# Cargo's test-executable boundary. Negative child tests start their binary
# directly and retain their explicit overrides.
if [ "$(uname -s)" = Linux ]; then
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='env -u SSL_CERT_FILE -u SSL_CERT_DIR'
fi

case "$mode" in
  unit)
    cargo test --locked ${features[@]+"${features[@]}"} --lib --no-run
    cargo test --locked ${features[@]+"${features[@]}"} --lib relay::cloud_http::tests::tls_diagnostic_ -- --nocapture

    slow_log="$temp/relay-node-slow-tests.log"
    slow_home="$temp/relay-node-slow-home"
    mkdir -p "$slow_home"
    HOME="$slow_home" cargo test --locked ${features[@]+"${features[@]}"} --lib -- "$slow_tests" --test-threads=4 \
      >"$slow_log" 2>&1 &
    slow_pid=$!

    main_status=0
    cargo test --locked ${features[@]+"${features[@]}"} --lib -- --skip "$slow_tests" --test-threads=4 || main_status=$?

    slow_status=0
    wait "$slow_pid" || slow_status=$?
    echo "::group::Unit tests run beside the others ($slow_tests)"
    cat "$slow_log"
    echo "::endgroup::"
    if [ "$slow_status" -ne 0 ]; then
      echo "::error::Unit tests under $slow_tests failed; their output is in the group above."
    fi
    if [ "$main_status" -ne 0 ] || [ "$slow_status" -ne 0 ]; then
      exit 1
    fi
    ;;
  rest)
    # Every integration test by name, so the library's unit tests are not
    # built and run again here. Without the default features, the ones that
    # need a production binary are left out, as `cargo test` leaves them out.
    needs_none='true'
    case " ${features[*]-} " in
      *' --no-default-features '*) needs_none='(.["required-features"] // []) == []' ;;
    esac
    tests=()
    while IFS= read -r name; do
      tests+=(--test "$name")
    done < <(cargo metadata --locked --no-deps --format-version 1 |
      jq -r ".packages[].targets[] | select(.kind == [\"test\"]) | select($needs_none) | .name")
    if [ "${#tests[@]}" -eq 0 ]; then
      echo "::error::Found no integration tests to run."
      exit 1
    fi
    # `cargo test` builds the examples as `cargo run --example` would.
    cargo build --locked ${features[@]+"${features[@]}"} --examples
    cargo test --locked ${features[@]+"${features[@]}"} --bins "${tests[@]}" -- --test-threads=4
    cargo test --locked ${features[@]+"${features[@]}"} --doc
    ;;
  *)
    echo "usage: ci-test.sh unit|rest [cargo feature flags]" >&2
    exit 2
    ;;
esac
