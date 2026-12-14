#!/usr/bin/env sh
# Install tag from the latest GitHub release.
# Usage: curl -fsSL https://github.com/TAG-UK/12ABG-Tools/releases/latest/download/install.sh | sh
# The script downloads tag, verifies it against the release's SHA256
# checksum or, when cosign is installed, its sigstore bundle, and installs it
# to ~/.local/bin (Linux) or /usr/local/bin (macOS root) with a PATH note.

set -eu

REPO="TAG-UK/12ABG-Tools"
WORKFLOW="release.yml"

detect_platform() {
	case "$(uname -s)" in
	Linux)
		case "$(uname -m)" in
		x86_64 | amd64) echo "linux-x86_64" ;;
		aarch64 | arm64) echo "linux-arm64" ;;
		*) echo "unsupported" ;;
		esac
		;;
	Darwin)
		case "$(uname -m)" in
		arm64 | aarch64) echo "macos-arm64" ;;
		*) echo "unsupported" ;;
		esac
		;;
	*) echo "unsupported" ;;
	esac
}

get_latest_release() {
	curl -fsSL "https://api.github.com/repos/$REPO/releases/latest"
}

get_checksum() {
	tag=$1
	asset=$2
	curl -fsSL "https://github.com/$REPO/releases/download/$tag/SHA256SUMS" |
		awk -v asset="$asset" '
			{
				name = $2
				sub(/^\*/, "", name)
				sub(/^\.\//, "", name)
				if (name == asset) { print $1; exit }
			}'
}

# Portable SHA256 helper: sha256sum on Linux, shasum on macOS.
sha256_of() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{ print $1 }'
	elif command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | awk '{ print $1 }'
	else
		echo "No SHA256 tool found (need sha256sum or shasum)." >&2
		exit 1
	fi
}

platform=$(detect_platform)
case "$platform" in
linux-x86_64) ASSET="tag" ;;
linux-arm64) ASSET="tag-linux-arm64" ;;
macos-arm64) ASSET="tag-macos-arm64" ;;
*)
	echo "Unsupported platform: $(uname -s) $(uname -m)." >&2
	echo "Supported: Linux x86_64, Linux arm64, macOS arm64." >&2
	exit 1
	;;
esac
os=${platform%%-*}

echo "Finding latest tag release..."
release=$(get_latest_release)
tag=$(printf '%s' "$release" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')
url="https://github.com/$REPO/releases/latest/download/$ASSET"

if [ -z "$tag" ]; then
	echo "Could not determine release details." >&2
	exit 1
fi
echo "Latest release: $tag"

tmp=$(mktemp "${TMPDIR:-/tmp}/tag.XXXXXX")
bundle_tmp=""
trap 'rm -f "$tmp" ${bundle_tmp:+"$bundle_tmp"}' EXIT HUP INT TERM

echo "Downloading $ASSET..."
curl -fsSL -o "$tmp" "$url"

verified=0
if command -v cosign >/dev/null 2>&1; then
	echo "Verifying sigstore bundle..."
	bundle_tmp=$(mktemp "${TMPDIR:-/tmp}/tag-bundle.XXXXXX")
	bundle_url="https://github.com/$REPO/releases/download/$tag/$ASSET.sigstore.json"
	if curl -fsSL -o "$bundle_tmp" "$bundle_url"; then
		if cosign verify-blob \
			--bundle "$bundle_tmp" \
			--certificate-identity-regexp "https://github.com/$REPO/.github/workflows/$WORKFLOW@refs/tags/.*" \
			--certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
			"$tmp"; then
			verified=1
			echo "Signature verified."
		else
			echo "Signature verification failed. Aborting." >&2
			exit 1
		fi
	else
		echo "Could not download sigstore bundle; falling back to checksum." >&2
	fi
else
	echo "cosign not found; skipping signature verification."
fi

if [ "$verified" -eq 0 ]; then
	echo "Fetching checksum..."
	expected=$(get_checksum "$tag" "$ASSET")
	if [ -z "$expected" ]; then
		echo "Checksum for $ASSET not found in SHA256SUMS." >&2
		exit 1
	fi
	actual=$(sha256_of "$tmp")
	if [ "$actual" != "$expected" ]; then
		echo "Checksum mismatch. Expected $expected, got $actual. Aborting." >&2
		exit 1
	fi
	echo "Checksum verified."
fi

install_dir="$HOME/.local/bin"
if [ "$os" = "macos" ] && [ "$(id -u)" -eq 0 ]; then
	install_dir="/usr/local/bin"
fi

mkdir -p "$install_dir"
install -m 0755 "$tmp" "$install_dir/tag"
rm -f "$tmp"

case ":$PATH:" in
*":$install_dir:"*) ;;
*)
	echo "Note: $install_dir is not on your PATH."
	echo "Add it with: export PATH=\"$install_dir:\$PATH\""
	;;
esac

echo "Installed tag $tag to $install_dir/$ASSET"
echo "Run 'tag --help' to verify."
