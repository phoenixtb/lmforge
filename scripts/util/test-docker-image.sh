#!/usr/bin/env bash
# Builds the container image and checks what the README promises about it.
# Needs Docker, and network for the build and for one small model.
set -euo pipefail
cd "$(dirname "$0")/../.."

IMAGE="${1:-lmforge:cpu-test}"
NAME="lmforge-image-test-$$"
MODEL="qwen3:0.6b:4bit"
KEY="image-test-key"

step() { echo "── $*"; }
fail() { echo "FAIL: $*" >&2; docker logs --tail 40 "$NAME" >&2 2>&1 || true; exit 1; }
cleanup() {
    docker rm -f -v "$NAME" >/dev/null 2>&1 || true
    docker volume rm "$NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

wait_healthy() {
    for _ in $(seq 1 60); do
        case "$(docker inspect -f '{{.State.Status}}/{{.State.Health.Status}}' "$NAME")" in
            running/healthy) return ;;
            exited/*) fail "the container exited" ;;
        esac
        sleep 1
    done
    fail "not healthy after 60 s"
}

# expect <status> <curl args…>
expect() {
    local want="$1" got; shift
    got=$(curl -s -o /dev/null -w '%{http_code}' -m 60 "$@") || true
    [ "$got" = "$want" ] || fail "expected $want, got $got: $*"
}

step "the Dockerfile uses the pinned Rust version"
rust=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml)
grep -q "^FROM rust:$rust-" Dockerfile || { echo "FAIL: rust-toolchain.toml pins $rust, the Dockerfile does not" >&2; exit 1; }

step "build"
docker build -t "$IMAGE" .

step "starts without network"
docker run -d --name "$NAME" --network none "$IMAGE" >/dev/null
wait_healthy
docker rm -f -v "$NAME" >/dev/null

step "an empty LMFORGE_UI_DIR turns the dashboard off"
docker run -d --name "$NAME" -p 127.0.0.1::11430 -e LMFORGE_UI_DIR= "$IMAGE" >/dev/null
wait_healthy
expect 404 "http://$(docker port "$NAME" 11430/tcp)/ui/"
docker rm -f -v "$NAME" >/dev/null

step "counts the memory limit of the container, not the RAM of its host"
docker run -d --name "$NAME" --memory 2g -p 127.0.0.1::11430 "$IMAGE" >/dev/null
wait_healthy
ram=$(curl -s -m 10 "http://$(docker port "$NAME" 11430/tcp)/lf/sysinfo")
[[ "$ram" == *'"mem_total_gb":2.0,'* ]] || fail "sysinfo: $ram"
docker rm -f -v "$NAME" >/dev/null

step "starts with a volume and a published port"
docker run -d --name "$NAME" -p 127.0.0.1::11430 -v "$NAME:/root/.lmforge" -e LMFORGE_API_KEY="$KEY" "$IMAGE" >/dev/null
wait_healthy
url="http://$(docker port "$NAME" 11430/tcp)"

step "runs without root, also what it starts"
users=$(docker exec "$NAME" ps -eo user= | sort -u)
[[ "$users" == *lmforge* && "$users" != *root* ]] || fail "processes run as: $users"

step "the dashboard and its files load"
expect 200 "$url/ui/"
page=$(curl -s "$url/ui/")
[[ "$page" =~ /ui/_app/[^\"]*\.js ]] || fail "the dashboard page names no script under /ui"
expect 200 "$url${BASH_REMATCH[0]}"

step "the host needs the key to change settings"
expect 401 -X POST "$url/lf/config" -H 'Content-Type: application/json' -d '{}'
expect 200 -X POST "$url/lf/config" -H 'Content-Type: application/json' -H "Authorization: Bearer $KEY" -d '{}'

step "a pulled model answers with the engine from the image"
docker exec "$NAME" lmforge pull "$MODEL" >/dev/null || fail "pull"
answer=$(curl -s -m 120 "$url/v1/chat/completions" -H 'Content-Type: application/json' \
    -d "{\"model\":\"$MODEL\",\"messages\":[{\"role\":\"user\",\"content\":\"Say hi. /no_think\"}],\"max_tokens\":40}")
grep -q '"finish_reason"' <<<"$answer" || fail "chat: $answer"
docker exec "$NAME" pgrep -f '^/opt/llamacpp/llama-server' >/dev/null || fail "another llama-server is running"

step "stops cleanly and keeps its data"
docker stop -t 30 "$NAME" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$NAME")" = 0 ] || fail "exit code after docker stop"
docker start "$NAME" >/dev/null
wait_healthy
models=$(docker exec "$NAME" lmforge models list)
[[ "$models" == *"$MODEL"* ]] || fail "the model is gone after a restart"

step "a volume of an earlier image, which belongs to root, is refused until it is handed over"
in_volume() { docker run --rm --user root --entrypoint "$1" -v "$NAME:/root/.lmforge" "$IMAGE" "${@:2}"; }
docker stop -t 30 "$NAME" >/dev/null
in_volume chown -R root:root /root/.lmforge
docker start "$NAME" >/dev/null
for _ in $(seq 1 20); do
    [ "$(docker inspect -f '{{.State.Status}}' "$NAME")" = exited ] && break
    sleep 1
done
docker logs --tail 5 "$NAME" 2>&1 | grep -qi "permission denied" || fail "no word about the permissions"
in_volume chown -R lmforge:lmforge /root/.lmforge
docker start "$NAME" >/dev/null
wait_healthy
models=$(docker exec "$NAME" lmforge models list)
[[ "$models" == *"$MODEL"* ]] || fail "the model is gone after the volume was handed over"

echo "OK: $IMAGE ($(docker image inspect -f '{{.Size}}' "$IMAGE" | awk '{printf "%d MB", $1/1e6}'))"
