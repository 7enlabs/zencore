#!/usr/bin/env bash
# Install the system libraries xcap/wayland/egl need to build on Linux.
# A package name that no longer exists on this runner image must not fail the
# step: apt-get aborts the whole batch (exit 100, nothing installed) when one
# name is unknown. Try the batch first (fast path), fall back to one package at
# a time, then prove with pkg-config that the modules the build probes exist.
set -uo pipefail

PKGS="pkg-config libclang-dev libxcb1-dev libxrandr-dev libdbus-1-dev libpipewire-0.3-dev libwayland-dev libegl-dev libgbm-dev libdrm-dev"
MODULES="wayland-client wayland-cursor wayland-egl egl gbm xcb xrandr dbus-1 libpipewire-0.3"

apt() { sudo timeout 120 apt-get "$@"; }

for attempt in 1 2 3; do
  apt update || echo "::warning::apt-get update failed (attempt $attempt)"
  if apt install -y $PKGS; then
    echo "batch install ok"
  else
    echo "::warning::batch install failed; retrying package by package"
    for p in $PKGS; do
      apt install -y "$p" || echo "::warning::could not install $p (name may have changed on this image)"
    done
  fi
  missing=""
  for m in $MODULES; do pkg-config --exists "$m" || missing="$missing $m"; done
  if [ -z "$missing" ]; then
    echo "all pkg-config modules present"
    exit 0
  fi
  echo "::warning::missing pkg-config modules:$missing (attempt $attempt)"
  if [ "$attempt" -eq 3 ]; then
    echo "::error::xcap system libraries still missing after 3 attempts:$missing"
    exit 1
  fi
  sleep 15
done
