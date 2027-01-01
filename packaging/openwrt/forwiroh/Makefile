# SPDX-License-Identifier: GPL-2.0-only

include $(TOPDIR)/rules.mk

PKG_NAME:=forwiroh
PKG_VERSION:=0.3.0
PKG_RELEASE:=1

PKG_SOURCE:=$(PKG_NAME)-$(PKG_VERSION)-vendor.tar.zst
PKG_SOURCE_URL:=@OPENWRT
PKG_SOURCE_PROTO:=cargo-vendor-github
PKG_VENDOR_REPO:=trufae/forwiroh
PKG_VENDOR_TAG:=v$(PKG_VERSION)
PKG_VENDOR_HASH:=bada59c49e2ca45a6700abd3039c852ac7e7acb0c6647cafd7cf2a73e25f2390
PKG_HASH:=7b0e7bff260e5bd6f0f87e4e2ae572a4ef2c1419b8e6acc96fac2b592797defe

PKG_MAINTAINER:=brainstorm <brainstorm@nopcode.org>
PKG_LICENSE:=MIT
PKG_LICENSE_FILES:=LICENSE

PKG_BUILD_PARALLEL:=1
# Workspace has two crates; only the CLI produces the binary we ship.
MAKE_PATH:=crates/forwiroh-cli

include $(INCLUDE_DIR)/package.mk
include $(INCLUDE_DIR)/rust-package.mk

define Package/forwiroh
  SECTION:=net
  CATEGORY:=Network
  SUBMENU:=VPN
  TITLE:=Port forwarding, SOCKS5 and VPN over Iroh
  URL:=https://github.com/trufae/forwiroh
  DEPENDS:=$(RUST_PKG_DEPENDS) +kmod-tun
endef

define Package/forwiroh/description
  Forwiroh connects trusted, paired devices through encrypted Iroh
  connections. It provides TCP forwards, reverse forwards, a SOCKS5
  proxy and (with a pre-provisioned TUN device) VPN routes, without
  needing a public IP address or router port forwarding.
  This package installs the forwiroh CLI and a procd service that runs
  "forwiroh serve".
endef

define Package/forwiroh/conffiles
/etc/config/forwiroh
/root/.local/state/forwiroh/
endef

define Package/forwiroh/install
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/forwiroh $(1)/usr/bin/
	$(INSTALL_DIR) $(1)/etc/init.d
	$(INSTALL_BIN) ./files/forwiroh.init $(1)/etc/init.d/forwiroh
	$(INSTALL_DIR) $(1)/etc/config
	$(INSTALL_CONF) ./files/forwiroh.config $(1)/etc/config/forwiroh
endef

$(eval $(call BuildPackage,forwiroh))
