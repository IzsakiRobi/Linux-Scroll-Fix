#!/usr/bin/env bash
# Build, inspect and test-install the package. Run as root on Arch Linux or
# Arch Linux ARM from the repository directory; for CI and throwaway containers.
set -euo pipefail

version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)
grep -qx "pkgver=${version}" packaging/arch/PKGBUILD
# makepkg refuses to run as root.
useradd -m builder
cp packaging/arch/{PKGBUILD,linux-scroll-fix.install} /home/builder/
# Build this checkout instead of downloading the tagged source.
git config --global --add safe.directory "${PWD}"
git archive --prefix="Linux-Scroll-Fix-${version}/" \
    -o "/home/builder/linux-scroll-fix-${version}.tar.gz" HEAD
chown -R builder: /home/builder
runuser -u builder -- env HOME=/home/builder PKGEXT=.pkg.tar.zst \
    bash -c 'cd ~ && makepkg --noconfirm'

package="linux-scroll-fix-${version}-1-$(uname -m).pkg.tar.zst"
cp "/home/builder/${package}" .
pacman -Qip "${package}"
pacman -Qlp "${package}"

pacman -U --noconfirm "${package}"
/usr/local/bin/linux-scroll-fixd --version
/usr/local/bin/linux-scroll-fixd --check-config
if ldd /usr/local/bin/linux-scroll-fix | grep 'not found'; then
    exit 1
fi
