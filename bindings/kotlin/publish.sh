#!/usr/bin/env bash

# Script for publishing the kotlin packages to Maven Central.
#
# The packages are not built locally. Instead, the unsigned packages built by CI and attached to
# the GitHub release are downloaded, signed, bundled and uploaded to the Central Portal. This way
# the published packages are exactly the ones built and tested on CI, and `ouisync-service-jvm`
# contains the native libraries for all the supported platforms (which would be hard to build
# locally due to cross-compilation).
#
# Before uploading, the script shows what's going to be published and asks for confirmation (skip
# with --yes). The deployment is then published automatically once the Central Portal validates it.
# Publishing can't be undone: a published version can never be changed or removed.
#
# Requires: curl, gpg, pass, tar, unzip, zip, base64, md5sum, sha1sum, sha256sum, sha512sum.

set -euo pipefail

program=$(basename "$0")

repo="equalitie/ouisync"
group_path="ie/equalit/ouinet"
# `session` is a Kotlin Multiplatform project which is published as one package per target
# (`session-jvm`, `session-android`) plus the root one (`session`) which ties them together.
all_packages=(session session-jvm session-android service-common service-jvm service-android android)

central_url="https://central.sonatype.com/api/v1/publisher"
signing_key_id="F2DDC823"

# Native libraries that `ouisync-service-jvm` must contain (`<jna resource prefix>/<library>`).
jvm_native_libs=(
    linux-x86-64/libouisync_service.so
    linux-aarch64/libouisync_service.so
    win32-x86-64/ouisync_service.dll
    win32-aarch64/ouisync_service.dll
    darwin-x86-64/libouisync_service.dylib
    darwin-aarch64/libouisync_service.dylib
)

usage() {
    echo "Usage:"
    echo ""
    echo "  $program [OPTIONS] <PACKAGE>..."
    echo "  $program [OPTIONS] --all"
    echo "  $program --help"
    echo ""
    echo "Options:"
    echo "  -t, --tag <TAG>  GitHub release to publish the packages from (default: the latest"
    echo "                   release, which doesn't include pre-releases, so use this option to"
    echo "                   publish a release candidate)"
    echo "  -y, --yes        Don't ask for confirmation before publishing"
    echo "  -n, --dry-run    Create the signed bundle but don't upload it"
    echo ""
    echo "Available packages: ${all_packages[*]}"
}

fail() {
    echo "$program: error: $*" >&2
    exit 1
}

info() {
    echo "==> $*" >&2
}

check_dependencies() {
    local missing=()

    for cmd in curl gpg gpgconf pass tar unzip zip base64 md5sum sha1sum sha256sum sha512sum; do
        command -v "$cmd" > /dev/null || missing+=("$cmd")
    done

    if [ ${#missing[@]} -gt 0 ]; then
        fail "missing required commands: ${missing[*]}"
    fi
}

latest_tag() {
    # `releases/latest` redirects to `releases/tag/<tag>`. This avoids the GitHub API (and its
    # rate limits and JSON parsing).
    local url
    url=$(curl -sSLf -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")
    echo "${url##*/}"
}

# Prints the download urls of all the kotlin package archives attached to the release.
release_asset_urls() {
    local tag=$1

    curl -sSLf -H "Accept: application/vnd.github+json" "https://api.github.com/repos/$repo/releases/tags/$tag" \
        | { grep -o '"browser_download_url": *"[^"]*\.kotlin\.tar\.gz"' || true; } \
        | sed 's/.*"\(https:[^"]*\)"$/\1/'
}

# Downloads and extracts the given package into the bundle directory. Prints the package version.
fetch_package() {
    local package=$1
    local urls=$2
    local artifact_id="ouisync-$package"

    # The version always starts with a digit. This avoids matching e.g. `ouisync-service-jvm` when
    # looking for `ouisync-service`.
    local url
    url=$(grep -E "/$artifact_id-[0-9][^/]*\.kotlin\.tar\.gz$" <<< "$urls" || true)

    if [ -z "$url" ]; then
        fail "package '$artifact_id' not found in release $tag"
    fi

    if [ "$(wc -l <<< "$url")" -ne 1 ]; then
        fail "multiple archives for package '$artifact_id' found in release $tag"
    fi

    local archive=${url##*/}
    local name=${archive%.tar.gz}
    local version=${name#"$artifact_id-"}
    version=${version%.kotlin}

    info "Downloading $archive"
    curl -sSLf -o "$work_dir/$archive" "$url"

    # The archive must contain a single top-level directory named after the archive with only
    # plain files in it.
    local entry
    while IFS= read -r entry; do
        case "$entry" in
        "$name/") ;;
        "$name/"*/* | *..*) fail "unexpected entry in $archive: '$entry'" ;;
        "$name/"*) ;;
        *) fail "unexpected entry in $archive: '$entry'" ;;
        esac
    done < <(tar -tzf "$work_dir/$archive")

    local dst="$bundle_dir/$group_path/$artifact_id/$version"
    mkdir -p "$dst"
    tar -xzf "$work_dir/$archive" -C "$dst" --strip-components=1 --no-same-owner --no-same-permissions

    # Sanity checks
    local file
    for file in "$dst"/*; do
        [ -f "$file" ] || fail "unexpected non-file in $archive: '${file##*/}'"

        case "${file##*/}" in
        "$artifact_id-$version".* | "$artifact_id-$version"-*) ;;
        *) fail "unexpected file in $archive: '${file##*/}'" ;;
        esac
    done

    [ -f "$dst/$artifact_id-$version.pom" ] || fail "$archive doesn't contain the pom"
    [ -f "$dst/$artifact_id-$version.module" ] || fail "$archive doesn't contain the gradle module metadata"

    if [ "$package" = "service-jvm" ]; then
        local jar="$dst/$artifact_id-$version.jar"
        local contents lib
        contents=$(unzip -Z1 "$jar")

        for lib in "${jvm_native_libs[@]}"; do
            grep -qxF "$lib" <<< "$contents" || fail "$artifact_id is missing the native library $lib"
        done
    fi

    echo "$version"
}

setup_gpg() {
    # Use a temporary keyring for signing. Don't export it as GNUPGHOME because `pass` needs the
    # user's own keyring to decrypt the secrets.
    gpg_home="$work_dir/gnupg"
    mkdir -m 700 "$gpg_home"

    signing_password=$(pass cenoers/ouinet/gpg-subkey-F2DDC823 | head -1)

    pass cenoers/ouinet/gpg-subkey-F2DDC823-armor \
        | gpg --homedir "$gpg_home" --batch --quiet --pinentry-mode loopback --passphrase-fd 3 --import \
            3<<< "$signing_password"
}

sign() {
    local file=$1

    gpg --homedir "$gpg_home" --batch --quiet --yes --pinentry-mode loopback --passphrase-fd 3 \
        --local-user "$signing_key_id!" --armor --detach-sign --output "$file.asc" "$file" \
        3<<< "$signing_password"

    gpg --homedir "$gpg_home" --batch --quiet --verify "$file.asc" "$file" 2> /dev/null || fail "failed to verify the signature of $file"
}

checksum() {
    local file=$1
    local algo

    for algo in md5 sha1 sha256 sha512; do
        "${algo}sum" "$file" | cut -d' ' -f1 | tr -d '\n' > "$file.$algo"
    done
}

auth_header() {
    local token username password
    token=$(pass cenoers/ouinet/central-token)
    username=$(grep username <<< "$token" | cut -d'>' -f 2 | cut -d'<' -f 1)
    password=$(grep password <<< "$token" | cut -d'>' -f 2 | cut -d'<' -f 1)

    printf 'Authorization: Bearer %s' "$(printf '%s:%s' "$username" "$password" | base64 -w0)"
}

# Asks the user to confirm publishing the packages. Returns success if they confirm.
confirm() {
    local kind="release"
    [[ "$version" == *-rc.* ]] && kind="release candidate"

    echo "Ready to publish to Maven Central:" >&2
    echo "  tag:      $tag ($kind)" >&2
    echo "  version:  $version" >&2
    echo "  packages: ${packages[*]}" >&2

    [ -t 0 ] || fail "not running interactively, use --yes to publish without confirmation"

    local answer
    read -r -p "Publish to Maven Central? This can't be undone. [y/N] " answer
    [[ "$answer" == [yY] || "$answer" == [yY][eE][sS] ]]
}

upload() {
    local bundle=$1
    local name=$2

    info "Uploading $bundle"

    local id
    id=$(curl -sSL --fail-with-body \
        -H @<(auth_header) \
        -F "bundle=@$bundle" \
        "$central_url/upload?name=$name&publishingType=AUTOMATIC")

    info "Uploaded deployment $id, waiting until it's published"

    # Publishing usually takes a few minutes, but can take longer when the Central Portal is busy.
    local timeout=$((60 * 60))
    local start=$SECONDS
    local response state last_state=""

    while true; do
        sleep 5

        response=$(curl -sSL --fail-with-body -X POST -H @<(auth_header) "$central_url/status?id=$id")
        state=$(sed -n 's/.*"deploymentState": *"\([A-Z_]*\)".*/\1/p' <<< "$response")

        if [ "$state" != "$last_state" ]; then
            info "Deployment $id: ${state:-unknown}"
            last_state=$state
        fi

        case "$state" in
        PENDING | VALIDATING | VALIDATED | PUBLISHING) ;;
        PUBLISHED)
            info "Published $version. It may take a while until builds can resolve it."
            return
            ;;
        *)
            echo "$response" >&2
            fail "deployment $id failed (state: ${state:-unknown})"
            ;;
        esac

        if [ $((SECONDS - start)) -ge "$timeout" ]; then
            fail "deployment $id still not published after $((timeout / 60)) minutes (it may still" \
                "finish, check https://central.sonatype.com/publishing/deployments)"
        fi
    done
}

# Parse arguments

tag=""
dry_run=false
yes=false
packages=()

while [ $# -gt 0 ]; do
    case "$1" in
    -h | --help)
        usage
        exit
        ;;
    -t | --tag)
        [ $# -ge 2 ] || fail "missing value for $1"
        tag=$2
        shift
        ;;
    -n | --dry-run)
        dry_run=true
        ;;
    -y | --yes)
        yes=true
        ;;
    --all)
        packages=("${all_packages[@]}")
        ;;
    -*)
        fail "unknown option '$1'"
        ;;
    *)
        [[ " ${all_packages[*]} " == *" $1 "* ]] || fail "unknown package '$1' (available: ${all_packages[*]})"
        packages+=("$1")
        ;;
    esac
    shift
done

if [ ${#packages[@]} -eq 0 ]; then
    usage
    exit 1
fi

check_dependencies

work_dir=$(mktemp -d)
bundle_dir="$work_dir/bundle"

cleanup() {
    # Only kill the agent of our temporary keyring, never the user's one.
    if [ -n "${gpg_home:-}" ]; then
        gpgconf --homedir "$gpg_home" --kill gpg-agent 2> /dev/null || true
    fi

    if [ "$dry_run" = true ]; then
        rm -rf "$work_dir/gnupg"
    else
        rm -rf "$work_dir"
    fi
}

trap cleanup EXIT

# Download

if [ -z "$tag" ]; then
    tag=$(latest_tag)

    [[ "$tag" == v* ]] || fail "failed to determine the latest release"
fi

info "Publishing packages from release $tag: ${packages[*]}"

urls=$(release_asset_urls "$tag")

[ -n "$urls" ] || fail "no kotlin packages found in release $tag"

version=""
for package in "${packages[@]}"; do
    package_version=$(fetch_package "$package" "$urls")

    if [ -n "$version" ] && [ "$version" != "$package_version" ]; then
        fail "version mismatch: $package has $package_version, expected $version"
    fi

    version=$package_version
done

# Make sure the packages belong to the release (the tag is `v` followed by the version).
[ "v$version" = "$tag" ] || fail "the version of the packages ($version) doesn't match the release $tag"

# Ask before doing anything else (signing might also ask for passwords).
if [ "$dry_run" = false ] && [ "$yes" = false ]; then
    confirm || fail "not publishing"
fi

# Sign and checksum

info "Signing"
setup_gpg

# Collect the files first so the signatures created in the loop are not picked up.
mapfile -d '' files < <(find "$bundle_dir" -type f -print0)

for file in "${files[@]}"; do
    sign "$file"
done

# Checksum also the signatures (same as gradle does).
mapfile -d '' files < <(find "$bundle_dir" -type f -print0)

for file in "${files[@]}"; do
    checksum "$file"
done

# Bundle and upload

bundle="$work_dir/ouisync-kotlin-$version.zip"
(cd "$bundle_dir" && zip -qr "$bundle" .)

if [ "$dry_run" = true ]; then
    info "Dry run, not uploading. The bundle is at $bundle"
else
    upload "$bundle" "ouisync-kotlin-$version"
fi
