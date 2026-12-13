#!/bin/sh
# Builds a signed pacman repository named "glimmerhud".
#   packaging/repo/pacman-repo.sh <dir with *.pkg.tar.zst> <output dir> <GPG key id>
# Packages and database are signed with the given key. On a non-Arch host, set
# REPO_ADD_IMAGE to an Arch container image (e.g. archlinux:base) to run repo-add there.
set -eu
pkgs=$1 out=$2 key=$3

mkdir -p "$out/x86_64"
cp "$pkgs"/*.pkg.tar.zst "$out/x86_64/"
cd "$out/x86_64"
for p in *.pkg.tar.zst; do
    gpg --batch --yes --local-user "$key" --detach-sign "$p"
done
if [ -n "${REPO_ADD_IMAGE:-}" ]; then
    docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/repo" -w /repo "$REPO_ADD_IMAGE" \
        repo-add glimmerhud.db.tar.gz *.pkg.tar.zst
else
    repo-add glimmerhud.db.tar.gz *.pkg.tar.zst
fi
for db in glimmerhud.db glimmerhud.files; do
    gpg --batch --yes --local-user "$key" --detach-sign "$db.tar.gz"
    # Static hosting doesn't keep symlinks: ship real copies.
    rm -f "$db" "$db.sig"
    cp "$db.tar.gz" "$db"
    cp "$db.tar.gz.sig" "$db.sig"
done
