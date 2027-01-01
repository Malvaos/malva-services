# Build and install the Malva session services.
#
#   make                       build everything (release)
#   make test                  run all tests
#   sudo make install          install into /usr/local (programs, systemd user units, D-Bus files, portal files, example configs)
#   make install DESTDIR=/tmp/pkg PREFIX=/usr     for a package
#
# Pass CARGO_FLAGS=--offline when there is no network.

PREFIX   ?= /usr/local
BINDIR   ?= $(PREFIX)/bin
LIBDIR   ?= $(PREFIX)/lib
DATADIR  ?= $(PREFIX)/share
UNITDIR  ?= $(LIBDIR)/systemd/user
DBUSDIR  ?= $(DATADIR)/dbus-1/services
PORTALDIR ?= $(DATADIR)/xdg-desktop-portal
DOCDIR   ?= $(DATADIR)/doc/malva-services
EXAMPLES ?= $(DATADIR)/malva-services/examples
CARGO    ?= cargo
CARGO_FLAGS ?=
TARGET   ?= target/release

DAEMONS = malva-settingsd malva-notifyd malva-alarmd malva-trashd malva-searchd malva-clipd malva-thumbd \
          malva-powerd malva-netd malva-btd malva-audiod malva-displayd malva-mountd malva-idled malva-portald malva-sessiond
PROGRAMS = $(DAEMONS) malvactl

.PHONY: all build test install uninstall clean

all build:
	$(CARGO) build --release --locked $(CARGO_FLAGS) $(addprefix -p ,$(PROGRAMS))

test:
	$(CARGO) test --locked $(CARGO_FLAGS)

install: build
	install -d $(DESTDIR)$(BINDIR) $(DESTDIR)$(UNITDIR) $(DESTDIR)$(DBUSDIR) $(DESTDIR)$(PORTALDIR)/portals $(DESTDIR)$(EXAMPLES)/conf $(DESTDIR)$(DOCDIR)
	for p in $(PROGRAMS); do install -m 0755 $(TARGET)/$$p $(DESTDIR)$(BINDIR)/$$p; done
	for u in packaging/systemd/*.service packaging/systemd/*.target; do \
	  sed 's|@BINDIR@|$(BINDIR)|g' $$u > $(DESTDIR)$(UNITDIR)/$$(basename $$u); chmod 0644 $(DESTDIR)$(UNITDIR)/$$(basename $$u); done
	for d in packaging/dbus/*.service; do \
	  sed 's|@BINDIR@|$(BINDIR)|g' $$d > $(DESTDIR)$(DBUSDIR)/$$(basename $$d); chmod 0644 $(DESTDIR)$(DBUSDIR)/$$(basename $$d); done
	install -m 0644 packaging/portal/malva.portal $(DESTDIR)$(PORTALDIR)/portals/malva.portal
	install -m 0644 packaging/portal/malva-portals.conf $(DESTDIR)$(PORTALDIR)/malva-portals.conf
	install -m 0644 packaging/conf/*.example $(DESTDIR)$(EXAMPLES)/conf/
	install -m 0644 packaging/systemd/hardening.conf.example $(DESTDIR)$(EXAMPLES)/
	install -m 0644 README.md LICENSE CHANGELOG.md docs/*.md $(DESTDIR)$(DOCDIR)/

uninstall:
	for p in $(PROGRAMS); do rm -f $(DESTDIR)$(BINDIR)/$$p; done
	rm -f $(DESTDIR)$(UNITDIR)/malva-*.service $(DESTDIR)$(UNITDIR)/malva-session.target
	for d in packaging/dbus/*.service; do rm -f $(DESTDIR)$(DBUSDIR)/$$(basename $$d); done
	rm -f $(DESTDIR)$(PORTALDIR)/portals/malva.portal $(DESTDIR)$(PORTALDIR)/malva-portals.conf
	rm -rf $(DESTDIR)$(EXAMPLES) $(DESTDIR)$(DOCDIR)

clean:
	$(CARGO) clean
