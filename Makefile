# Noite: one image, one service (`noite`: runner + Caddy + control UI +
# tenant fleets) plus the bundled RustFS store. Dev runs the same service from
# the Dockerfile's `dev` target with the sources bind-mounted.

# The compose CLI for this host: docker when present, else podman.
COMPOSE_CMD ?= $(shell command -v docker >/dev/null 2>&1 && echo 'docker compose' || echo 'podman compose')
# `PROJECT` names the compose project of every target that touches one:
# `-p $(PROJECT)` is load-bearing, not decoration — a compose file's top-level
# `name:` beats COMPOSE_PROJECT_NAME, so without the flag `make dev PROJECT=x`
# still lands in the `noite` project and recreates the default stack.
PROJECT ?= noite

-include .env
export

# `PROJECT` becomes an engine argv (`-p`), so it is validated once, from the
# environment (`$$PROJECT` is never spliced into shell text): a stray value
# fails here instead of turning into a compose flag. The check is on the WHOLE
# value — a newline would pass a per-line `grep` and then split a recipe into a
# second shell command (`NR > 1` refuses that). (`case` cannot be used: make
# counts the `)` in every `case` pattern and ends `$(shell …)` early.)
_PROJECT_OK := $(shell printf '%s' "$$PROJECT" | awk 'NR > 1 { bad = 1 } /^[a-z0-9][a-z0-9_-]*$$/ { ok = 1 } END { print (ok && !bad) ? "ok" : "bad" }')
ifneq ($(_PROJECT_OK),ok)
$(error PROJECT="$(PROJECT)" is not a compose project name (lowercase a-z, 0-9, '-' and '_', starting with a letter or digit))
endif

# Both docker compose and podman-compose resolve host paths in these files
# relative to the first -f file's directory (docker/), so no
# --project-directory flag (which podman-compose rejects outright).
#
# COMPOSE itself is assembled below, once every overlay is known: it is
# `override … :=` so neither an environment value nor `make … COMPOSE=…` can
# drop `-p $(PROJECT)` and land back in the default project, and that also
# means a plain `COMPOSE += …` would be ignored — extend COMPOSE_FILES.
# Scope of the guarantee: `-p $(PROJECT)` only. COMPOSE_CMD and COMPOSE_FILES
# stay overridable because they are spliced into every recipe and an operator
# legitimately picks an engine there (self-supplied: an override can already
# run any command through make).
COMPOSE_FILES := -f docker/compose.yaml

# NOTE: keep conditionals in quoted form and avoid `$(if …)` — the repo linter
# runs shellcheck in bash mode on Makefiles, where `$(if …)` parses as an if-
# expression inside command substitution and aborts all later checks. Quoted
# conditionals and `$(or $(and …))` exports are equally valid GNU make syntax
# and stay parseable.
# pi-lens-ignore: shellcheck-14-1073
# pi-lens-ignore: shellcheck-14-1050
# pi-lens-ignore: shellcheck-14-1072
# Multi installs layer the cgroup grant onto every compose invocation the
# same way production does (single installs need nothing). The decision
# mirrors the runner's parse_tenancy through docker/lib.sh (make cannot
# source shell, so this runs one probe subshell): explicit NOITE_TENANCY
# wins, otherwise a localhost-family BASE_DOMAIN means single.
_TENANCY := $(shell NOITE_TENANCY='$(NOITE_TENANCY)' BASE_DOMAIN='$(or $(BASE_DOMAIN),localhost)' sh -c '. docker/lib.sh && is_multi_tenancy && echo multi || echo single')
ifeq ($(_TENANCY),multi)
COMPOSE_FILES += -f docker/compose.multi.yaml
endif

# Every compose invocation in this file, with the project first: a compose
# file's `name:` is only a default and must never decide which stack a target
# touches. `COMPOSE_CMD` is the knob for another engine.
override COMPOSE := $(COMPOSE_CMD) -p $(PROJECT) $(COMPOSE_FILES)

# The compose file bind-mounts the host engine socket (`DOCKER_SOCKET`,
# default /var/run/docker.sock). Rootless Podman has none there, and unlike
# Docker (which materializes a directory) it refuses a missing bind source:
# `statfs /var/run/docker.sock: no such file or directory`. Sandbox
# containers need a rootful engine anyway (NOITE_SANDBOX in .env.example),
# so with no explicit DOCKER_SOCKET and no host socket, mount /dev/null (the
# runner treats a non-socket as no engine) and switch the sandbox plane off
# unless NOITE_SANDBOX is already set.
ifeq ($(DOCKER_SOCKET)$(wildcard /var/run/docker.sock),)
DOCKER_SOCKET := /dev/null
ifeq ($(NOITE_SANDBOX),)
NOITE_SANDBOX := 0
endif
endif

.PHONY: help up up-prod e2e e2e-isolation e2e-down dev dev-host logs doctor backup restore down nuke usage

COMPOSE_BUILD := $(COMPOSE) -f docker/compose.build.yaml
COMPOSE_DEV := $(COMPOSE) -f docker/compose.dev.yaml
ENGINE ?= $(shell command -v docker >/dev/null 2>&1 && echo docker || echo podman)
# The host the dev stack answers on: `BASE_DOMAIN` from .env, else the shipped
# dev default. Never bare `localhost` — the control UI and every app/preview
# host must share one registrable domain to be same-site.
DEV_BASE ?= $(or $(BASE_DOMAIN),noite.localhost)
HOST_IP ?= $(shell ip route get 1.1.1.1 2>/dev/null | awk '{for (i=1;i<=NF;i++) if ($$i == "src") {print $$(i+1); exit}}')
# `make dev-host` adds the LAN IP to the control hosts, plus BETTER_AUTH_URL's
# host when it is neither the dev base nor already listed: the runner refuses
# to boot unless the passkey origin is a served control host, so the README's
# phone setup (`BETTER_AUTH_URL=https://noite.local`) needs no
# `CONTROL_EXTRA_HOSTS` prefix.
comma := ,
empty :=
space := $(empty) $(empty)
AUTH_HOST = $(shell printf '%s' '$(BETTER_AUTH_URL)' | sed -E 's#^[A-Za-z]+://##; s#[:/].*##')
DEV_HOST_EXTRA = $(subst $(space),$(comma),$(strip $(HOST_IP) $(filter-out $(DEV_BASE) $(subst $(comma),$(space),$(CONTROL_EXTRA_HOSTS)),$(AUTH_HOST))))

help:
	@echo "  make up        build the image from the tree and start"
	@echo "  make up-prod   start from the GHCR release image (no build)"
	@echo "  make dev       dev: cargo watch runner + vite dev control UI, same service"
	@echo "  make dev-host  dev + control UI reachable from LAN (Host: <lan-ip>)"
	@echo "  make logs      follow the noite service + rustfs"
	@echo "  make usage     cost harness: stats delta over WINDOW s (default 600)"
	@echo "  make e2e       pre-release lane: image + doctor + Playwright (TAG=<sha> pulls GHCR)"
	@echo "  make e2e-isolation  the same lane in multi-tenant mode + hostile-tenant spec"
	@echo "    lane knobs: E2E_WORKERS=3 (spec files in parallel), E2E_IMAGE=<tag>"
	@echo "      (prebuilt image, no build), E2E_KEEP=1 (leave the stack up),"
	@echo "      E2E_SUITE=fast (tagged PR gate) or release (default, every spec)"
	@echo "      E2E_SLOT=<n> (parallel lane, default 0 = today's lane) or auto"
	@echo "      (first free slot); E2E_SLOT=<n> make e2e-down stops that slot"
	@echo "  make e2e-upgrade  refusal lane: old seed boots, tree refuses pre-reset data (PREV_TAG/E2E_IMAGE/E2E_SLOT)"
	@echo "  make backup    encrypted off-host archive (NOITE_BACKUP_RECIPIENT; stops stack briefly)"
	@echo "  make restore   replace volumes (FROM=<dir>, NOITE_BACKUP_IDENTITY=<file>)"
	@echo "  make down      stop (keeps volumes)"
	@echo "  make nuke      stop + delete volumes + local D1/SQLite state"
	@echo ""
	@echo "UI: http://$(DEV_BASE):$${HTTP_PORT:-9080}  API: http://api.$(DEV_BASE):$${HTTP_PORT:-9080}"
	@echo "apps: http://<slug>.$(DEV_BASE):$${HTTP_PORT:-9080}"

# `--force-recreate`: podman-compose does not recreate a container whose image
# changed (docker compose does), so a rebuild would otherwise keep the old
# bytes running.
up:
	@echo "project $(PROJECT)"
	$(COMPOSE_BUILD) up -d --build --force-recreate
	@echo "open http://$(DEV_BASE):$${HTTP_PORT:-9080}"

# Release deploy (any host): pull the image (the `alpha` channel unless
# NOITE_IMAGE overrides it), never build.
up-prod:
	@echo "project $(PROJECT)"
	$(COMPOSE) up -d --pull always --force-recreate

e2e:
	sh docker/e2e-local.sh

e2e-isolation:
	E2E_TENANCY=multi sh docker/e2e-local.sh

e2e-down:
	sh docker/e2e-local.sh down

e2e-upgrade:
	sh docker/e2e-upgrade.sh

e2e-upgrade-down:
	sh docker/e2e-upgrade.sh down

dev:
	@echo "project $(PROJECT)"
	$(COMPOSE_DEV) up -d --build --force-recreate
	@echo "dev — runner: cargo watch · control: vite dev (first boot compiles: minutes)"
	@echo "open http://$(DEV_BASE):$${HTTP_PORT:-9080}  (make logs)"

dev-host:
	@if [ -z "$(HOST_IP)" ]; then echo "error: could not detect LAN IP; retry as \`make dev-host HOST_IP=192.168.x.x\`"; exit 1; fi
	@echo "project $(PROJECT)"
	CONTROL_EXTRA_HOSTS="$${CONTROL_EXTRA_HOSTS:+$$CONTROL_EXTRA_HOSTS,}$(DEV_HOST_EXTRA)" $(COMPOSE_DEV) up -d --build --force-recreate
	@echo "dev-host — control UI on LAN at http://$(HOST_IP):$${HTTP_PORT:-9080}"

logs:
	$(COMPOSE) logs -f noite rustfs

backup:
	sh docker/backup.sh "$(DEST)"

restore:
	@if [ -z "$(FROM)" ]; then echo "usage: NOITE_BACKUP_IDENTITY=<file> make restore FROM=backups/<stamp>"; exit 1; fi
	sh docker/restore.sh "$(FROM)"

doctor:
	sh docker/doctor.sh

# Cost harness (spec T0.2): samples /v1/admin/stats, container stats and /data
# over WINDOW seconds (default 600) and prints one table for baselines.
usage:
	sh docker/usage.sh "$${WINDOW:-600}"

# Never destroy data on a plain stop.
down:
	@echo "project $(PROJECT)"
	-$(COMPOSE) down --remove-orphans

# Explicit nuke: every volume of this project and the e2e lane, plus local
# vite/wrangler/void state. The extra container/volume sweep lives in
# `remove_project` (docker/lib.sh): podman-compose's `down -v` is only
# best-effort, so remove what it leaves behind by project label, name, and
# volume mount (an unlabeled sibling container holding a volume fails its rm).
# pi-lens-ignore: shellcheck-14-1091
nuke:
	@echo "project $(PROJECT)"
	-$(COMPOSE_DEV) down -v --remove-orphans
	-$(COMPOSE) down -v --remove-orphans
	-$(COMPOSE_CMD) -p noite-e2e -f docker/compose.yaml -f docker/compose.e2e.yaml down -v --remove-orphans
	-@for s in 1 2 3 4 5 6 7 8; do $(COMPOSE_CMD) -p noite-e2e-$$s -f docker/compose.yaml -f docker/compose.e2e.yaml down -v --remove-orphans; done
	-$(COMPOSE_CMD) -p noite-upg -f docker/compose.yaml -f docker/compose.e2e.yaml down -v --remove-orphans
	-@for s in 1 2 3 4 5 6 7 8; do $(COMPOSE_CMD) -p noite-upg-$$s -f docker/compose.yaml -f docker/compose.e2e.yaml down -v --remove-orphans; done
	@CLI=$(ENGINE) sh -c '. ./docker/lib.sh && remove_project "$$@"' nuke $(PROJECT) noite-e2e noite-e2e-1 noite-e2e-2 noite-e2e-3 noite-e2e-4 noite-e2e-5 noite-e2e-6 noite-e2e-7 noite-e2e-8 noite-upg noite-upg-1 noite-upg-2 noite-upg-3 noite-upg-4 noite-upg-5 noite-upg-6 noite-upg-7 noite-upg-8
	rm -rf apps/noite/.wrangler apps/noite/.void
