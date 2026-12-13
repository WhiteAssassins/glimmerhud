#!/bin/sh
# Builds a signed apt repository ("stable" suite, "main" component).
#   packaging/repo/apt-repo.sh <dir with *.deb> <output dir> <GPG key id>
# Needs apt-ftparchive (package apt-utils).
set -eu
debs=$1 out=$2 key=$3

mkdir -p "$out/pool/main"
cp "$debs"/*.deb "$out/pool/main/"
cd "$out"
for arch in amd64 i386; do
    dir=dists/stable/main/binary-$arch
    mkdir -p "$dir"
    apt-ftparchive --arch "$arch" packages pool > "$dir/Packages"
    gzip -9kn "$dir/Packages"
done
apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=glimmerhud \
    -o APT::FTPArchive::Release::Label=glimmerhud \
    -o APT::FTPArchive::Release::Suite=stable \
    -o APT::FTPArchive::Release::Codename=stable \
    -o APT::FTPArchive::Release::Architectures="amd64 i386" \
    -o APT::FTPArchive::Release::Components=main \
    release dists/stable > Release.tmp
mv Release.tmp dists/stable/Release
gpg --batch --yes --local-user "$key" --clearsign -o dists/stable/InRelease dists/stable/Release
gpg --batch --yes --local-user "$key" --armor --detach-sign -o dists/stable/Release.gpg dists/stable/Release
