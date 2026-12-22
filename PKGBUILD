# Maintainer: koi (GitHub: kafudz)
_pkgname=rwm
pkgname=$_pkgname-git
pkgver=0.2.23
pkgrel=1
pkgdesc="Dynamic window manager for X11 with a built-in status bar and screen locker"
arch=('x86_64' 'aarch64')
url="https://github.com/kafudz/rwm"
license=('MIT')

# Pure Rust X11 protocol implementation (x11rb) means no libX11 runtime dependency.
depends=('glibc' 'gcc-libs' 'pam')
makedepends=('cargo' 'git' 'rust' 'clang')

# CRITICAL: Arch clean chroots have no fonts. fontdb will panic in tests without this.
checkdepends=('ttf-dejavu' 'fontconfig')

optdepends=(
  'xterm: default terminal bound to Mod+Return and Terminal=true applications'
  'vexterm: optional fallback terminal used automatically when xterm is not installed'
  'xorg-xinit: for starting the X server and WM via startx'
  'networkmanager: Wi-Fi/ethernet status and network popup (nmcli)'
  'libpulse: volume status and controls (pactl)'
  'brightnessctl: brightness keys and system popup'
  'bluez-utils: Bluetooth status icon and popup (bluetoothctl)'
  'i3lock: external screen locker alternative (the built-in PAM locker is the default)'
  'libnotify: desktop notifications (notify-send)'
)
provides=("$_pkgname")
conflicts=("$_pkgname")

# Cargo's release profile handles stripping and LTO. We disable makepkg's
# stripping, LTO, and debug injection to prevent double-stripping artifacts
# and ensure the binary exactly matches local `cargo build --release` validation.
options=('!strip' '!lto' '!debug')

# Override to build from a local clone (committed state only), e.g.:
#   _repo=file:///home/koi/Github/rwm makepkg -sri
_repo=${_repo:-$url.git}
# VCS package: tracks main and regenerates pkgver from git history in
# pkgver() below, so checksums are SKIP (a moving branch has no fixed hash).
source=("$pkgname::git+$_repo#branch=main")
sha256sums=('SKIP')

pkgver() {
  cd "$pkgname"
  # Gracefully handle repositories with or without git tags
  local _tag=$(git describe --tags --abbrev=0 2>/dev/null || echo "0.2.23")
  local _commits=$(git rev-list --count HEAD)
  local _hash=$(git rev-parse --short HEAD)
  printf "%s.r%s.g%s" "${_tag#v}" "$_commits" "$_hash"
}

prepare() {
  cd "$pkgname"
  # Fetch dependencies offline to ensure reproducible builds in clean chroots
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  
  # Isolate Cargo from makepkg's environment flags
  unset RUSTFLAGS DEBUG_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  
  # --frozen ensures Cargo uses the exact Cargo.lock without network access
  cargo build --frozen --release
}

check() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  unset RUSTFLAGS DEBUG_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  
  # Tests require system fonts (fontdb) to pass in a clean chroot
  cargo test --frozen --release
}

package() {
  cd "$pkgname"
  
  # Install the binary
  install -Dm755 "target/release/$_pkgname" "$pkgdir/usr/bin/$_pkgname"
  
  # Install documentation and license
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  
  # Display-manager session: the wrapper runs ~/.xinitrc when present
  # (same setup as startx), otherwise rwm directly.
  install -Dm755 contrib/$_pkgname-session "$pkgdir/usr/bin/$_pkgname-session"
  install -Dm644 contrib/$_pkgname.desktop "$pkgdir/usr/share/xsessions/$_pkgname.desktop"

  # PAM service for the built-in screen locker (auth via system-auth).
  install -Dm644 contrib/pam.d/$_pkgname "$pkgdir/etc/pam.d/$_pkgname"
}

backup=('etc/pam.d/rwm')