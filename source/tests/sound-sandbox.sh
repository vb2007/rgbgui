#!/bin/bash
# Tests the G733 equalizer (src/devices/g733_sound.rs) against a private PipeWire with two
# fake outputs. It never reaches your own sound: bwrap gives it an empty /run, /tmp and /home,
# no sound devices and no network. Needs bwrap, PipeWire and WirePlumber 0.5. About two minutes.
# With a test's name it runs only that one.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "${1:-}" = inside ]; then
  export HOME=/tmp/home XDG_RUNTIME_DIR=/tmp/run RGBGUI_SOUND_SANDBOX=1
  export XDG_CONFIG_HOME=$HOME/.config XDG_STATE_HOME=$HOME/.state
  unset PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS
  mkdir -p -m 700 "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME/pipewire/pipewire.conf.d" "$XDG_STATE_HOME"
  cat > "$XDG_CONFIG_HOME/pipewire/pipewire.conf.d/fake.conf" <<'CONF'
context.objects = [
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = "headset"
      media.class = Audio/Sink audio.position = [ FL FR ] monitor.channel-volumes = false
      priority.session = 1000 alsa.components = "USB046d:0afe" object.linger = true } }
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = "speakers"
      media.class = Audio/Sink audio.position = [ FL FR ] priority.session = 500
      object.linger = true } }
]
CONF
  pipewire 2> /tmp/pipewire.log &
  export PIPEWIRE_PID=$!
  sleep 1
  wireplumber -p policy 2> /tmp/wireplumber.log &
  export WIREPLUMBER_PID=$!
  sleep 2
  exec "$2" --exact "devices::g733_sound::sandbox::$3" --ignored --nocapture
fi

bin=$(cargo test --lib --no-run --message-format=json 2>/dev/null |
  grep -o '"executable":"[^"]*"' | tail -1 | cut -d'"' -f4)
for test in ${1:-in_the_sandbox comes_back_with_pipewire comes_back_with_the_rest}; do
  timeout 150 bwrap --unshare-all --die-with-parent --ro-bind / / --dev /dev --proc /proc \
    --tmpfs /run --tmpfs /tmp --tmpfs /home --tmpfs /mnt \
    --ro-bind "$bin" /mnt/test --ro-bind "$PWD/tests/sound-sandbox.sh" /mnt/run.sh \
    --chdir /tmp bash /mnt/run.sh inside /mnt/test "$test"
done
