Name:           wisp
Version:        0.1.0
Release:        1%{?dist}
Summary:        Voice and vision desktop agent for Wayland
License:        MIT OR Apache-2.0
URL:            https://github.com/fr-anz/wisp
Source0:        %{url}/archive/refs/tags/v%{version}.tar.gz#/%{name}-%{version}.tar.gz
# Prepare with cargo vendor --locked and include its .cargo/config.toml.
Source1:        wisp-vendor-%{version}.tar.gz
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  gcc-c++
BuildRequires:  systemd-rpm-macros

%description
Wisp provides desktop control, settings, voice commands and a Wayland HUD.

%prep
%autosetup -a 1

%build
export CARGO_NET_OFFLINE=true
cargo build --release --locked -p wisp

%install
install -Dm755 target/release/wisp -t %{buildroot}%{_bindir}
for alias in wispd wisp-setup wisp-app; do
    ln -s wisp %{buildroot}%{_bindir}/$alias
done
install -Dm644 assets/wisp.desktop -t %{buildroot}%{_datadir}/applications
install -Dm644 assets/wisp.svg -t %{buildroot}%{_datadir}/icons/hicolor/scalable/apps
install -Dm644 assets/wisp-symbolic.svg -t %{buildroot}%{_datadir}/icons/hicolor/symbolic/apps
install -Dm644 packaging/arch/wispd.service -t %{buildroot}%{_userunitdir}
gnome_id=wisp@fr-anz.github.io
install -Dm644 gnome/$gnome_id/extension.js gnome/$gnome_id/metadata.json -t %{buildroot}%{_datadir}/gnome-shell/extensions/$gnome_id
kwin=%{buildroot}%{_datadir}/kwin/scripts/dev.wisp.kwin
install -Dm644 kwin/wisp-kwin/metadata.json -t "$kwin"
install -Dm644 kwin/wisp-kwin/contents/code/main.js -t "$kwin/contents/code"

%files
%license LICENSE-MIT LICENSE-APACHE THIRD-PARTY-NOTICES
%doc README.md docs/drive.md docs/providers.md docs/gnome.md
%{_bindir}/wisp
%{_bindir}/wispd
%{_bindir}/wisp-setup
%{_bindir}/wisp-app
%{_datadir}/applications/wisp.desktop
%{_datadir}/icons/hicolor/scalable/apps/wisp.svg
%{_datadir}/icons/hicolor/symbolic/apps/wisp-symbolic.svg
%{_datadir}/gnome-shell/extensions/wisp@fr-anz.github.io
%{_datadir}/kwin/scripts/dev.wisp.kwin
%{_userunitdir}/wispd.service
