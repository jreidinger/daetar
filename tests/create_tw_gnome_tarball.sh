#!/usr/bin/env bash

podman build -t opensuse-gnome-test-image . && podman create --replace --name opensuse-gnome-test opensuse-gnome-test-image && podman export opensuse-gnome-test | zstd -19 -T0 -o test_tw_gnome.tar.zst
