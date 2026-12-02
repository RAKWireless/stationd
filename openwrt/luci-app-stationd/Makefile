include $(TOPDIR)/rules.mk

LUCI_TITLE:=Basics Station (stationd)
LUCI_DEPENDS:=+luci-base +stationd
PKG_MAINTAINER:=RAKwireless

include $(TOPDIR)/feeds/luci/luci.mk

# call BuildPackage - OpenWrt buildroot signature
$(eval $(call BuildPackage,luci-app-stationd))
