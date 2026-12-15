#!/bin/sh
set -eu
cd "$(dirname "$0")/../../.."
exec cargo test -p spaghetti-engine --lib router::airplay_tests::live_airplay_receiver -- --exact --ignored --nocapture
