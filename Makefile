# Thin wrapper over cargo. Binaries land in target/$(PROFILE)/.
#
#   make            build server and client
#   make server     the GDB server  (opensda-server)
#   make client     the flash client (opensda)
#   make gui        the flash window (opensda-gui); not part of `make`
#   make deb        Debian package of both, installed under /opt/e200-toolchain,
#                   as target/opensda-git<date>.<hash12>[.dirty].deb
#   make PROFILE=debug ...   unoptimised build

CARGO   ?= cargo
PROFILE ?= release

ifeq ($(PROFILE),release)
CARGOFLAGS += --release
endif

.PHONY: all server client gui test deb clean

all: server client

server:
	$(CARGO) build $(CARGOFLAGS) -p opensda-server

client:
	$(CARGO) build $(CARGOFLAGS) -p opensda

gui:
	$(CARGO) build $(CARGOFLAGS) -p opensda-gui -p opensda-server

test:
	$(CARGO) test $(CARGOFLAGS) -p opensda-server -p opensda

# Always packages the release build. See packaging/build-deb.sh for the
# contents and the DEB_PREFIX, DEB_VERSION and DEB_MAINTAINER overrides.
deb:
	$(CARGO) build --release -p opensda-server -p opensda
	packaging/build-deb.sh

clean:
	$(CARGO) clean
