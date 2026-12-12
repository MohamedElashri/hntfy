PREFIX ?= $(HOME)/.local
DATADIR ?= $(PREFIX)/share
BINDIR ?= $(PREFIX)/bin
CARGO ?= cargo
TARGET_DIR ?= target
PROFILE ?= release
APP_ID := io.github.melashri.Hntfy
ARTIFACT_DIR := $(if $(filter dev,$(PROFILE)),debug,$(PROFILE))

.PHONY: build run install test
build:
	$(CARGO) build --locked --profile $(PROFILE) --target-dir "$(TARGET_DIR)"

run:
	$(CARGO) run --locked --target-dir "$(TARGET_DIR)" -- $(ARGS)

install: build
	install -d "$(DESTDIR)$(BINDIR)" \
		"$(DESTDIR)$(DATADIR)/applications" "$(DESTDIR)$(DATADIR)/dbus-1/services" \
		"$(DESTDIR)$(DATADIR)/icons/hicolor/256x256/apps"
	install -m 755 "$(TARGET_DIR)/$(ARTIFACT_DIR)/hntfy" "$(DESTDIR)$(BINDIR)/hntfy"
	install -m 644 "data/$(APP_ID).png" "$(DESTDIR)$(DATADIR)/icons/hicolor/256x256/apps/"
	sed 's|@BINDIR@|$(BINDIR)|g' "data/$(APP_ID).desktop.in" > "$(DESTDIR)$(DATADIR)/applications/$(APP_ID).desktop"
	sed 's|@BINDIR@|$(BINDIR)|g' "data/$(APP_ID).service.in" > "$(DESTDIR)$(DATADIR)/dbus-1/services/$(APP_ID).service"

test:
	$(CARGO) test --locked --target-dir "$(TARGET_DIR)"
