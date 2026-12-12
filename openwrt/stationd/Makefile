include $(TOPDIR)/rules.mk

PKG_NAME:=stationd
PKG_VERSION:=0.5.1
PKG_RELEASE:=1

PKG_SOURCE:=$(PKG_NAME)-$(PKG_VERSION).tar.gz
PKG_SOURCE_URL:=https://codeload.github.com/RAKWireless/stationd/tar.gz/v$(PKG_VERSION)?
PKG_HASH:=c206fed2fba9a806ed3df061959c084af6b57590f36a6d0c36d9a96f7a26187d

PKG_MAINTAINER:=Xose Pérez <xose.perez@rakwireless.com>
PKG_LICENSE:=MIT BSD-3-Clause
PKG_LICENSE_FILES:=LICENSE THIRD-PARTY-NOTICES

PKG_BUILD_DEPENDS:=rust/host protobuf/host

include $(INCLUDE_DIR)/package.mk
include $(TOPDIR)/feeds/packages/lang/rust/rust-package.mk

export CXX:=$(TARGET_CXX_NOCACHE)
CARGO_VARS += PROTOC=$(STAGING_DIR_HOSTPKG)/bin/protoc

# No CONFLICTS with rak-basicstation, the name this package had up to 0.3.x: opkg refuses
# to install over a conflicting package, and removing the old one first would delete its
# UCI config, which it never declared as a conffile. Both can be installed side by side
# while the uci-defaults script below carries the settings over.
define Package/stationd
	SECTION:=rak
	CATEGORY:=RAK
	TITLE:=Basics Station protocol daemon
	URL:=https://github.com/RAKWireless/stationd
	DEPENDS:=+libstdcpp
endef

define Package/stationd/description
	stationd implements the LoRa Basics(TM) Station LNS and CUPS protocols on top of
	an existing radio stack: ChirpStack Concentratord or the Semtech UDP packet forwarder.
endef

define Package/stationd/conffiles
/etc/config/stationd
endef

define Package/stationd/install
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) $(PKG_INSTALL_DIR)/bin/* $(1)/usr/bin

	$(INSTALL_DIR) $(1)/etc/init.d
	$(INSTALL_BIN) ./files/stationd.init $(1)/etc/init.d/stationd

	$(INSTALL_DIR) $(1)/lib/functions
	$(INSTALL_BIN) ./files/stationd.sh $(1)/lib/functions

	$(INSTALL_DIR) $(1)/etc/config
	$(INSTALL_CONF) ./files/stationd.config $(1)/etc/config/stationd

	# Pristine copy of the default UCI config. The migration script compares against it,
	# so it never overwrites settings an operator has already made.
	$(INSTALL_DIR) $(1)/usr/share/stationd
	$(INSTALL_DATA) ./files/stationd.config $(1)/usr/share/stationd/stationd.config

	$(INSTALL_DIR) $(1)/etc/uci-defaults
	$(INSTALL_BIN) ./files/stationd.uci-defaults $(1)/etc/uci-defaults/90_stationd_migrate

	# The binary carries code under notices that binary distributions must reproduce.
	$(INSTALL_DIR) $(1)/usr/share/doc/stationd
	$(INSTALL_DATA) $(PKG_BUILD_DIR)/LICENSE $(PKG_BUILD_DIR)/THIRD-PARTY-NOTICES $(1)/usr/share/doc/stationd/
endef

define Build/Prepare
	$(PKG_UNPACK)
	(cd $(PKG_BUILD_DIR) && rm -rf .cargo)
	$(Build/Patch)
endef

define Build/Compile
	$(call Build/Compile/Cargo)
endef

$(eval $(call RustBinPackage,stationd))
$(eval $(call BuildPackage,stationd))
