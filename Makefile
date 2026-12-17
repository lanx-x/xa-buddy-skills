SKILL ?= all
TARGET ?=
SERVER_URL ?=
ADMIN_TOKEN ?=
DEPLOY_DIR ?=
SSH_HOST ?=
RESTART_CMD ?=
DRY_RUN ?= 0

SCRIPT := ./scripts/skill.sh

.PHONY: help list build package deploy test release clean

help:
	@echo "xa-buddy-skills build / package / deploy helper"
	@echo ""
	@echo "Targets:"
	@echo "  make list                                        List all skills and versions"
	@echo "  make build   [SKILL=gua|llm|...|all] [TARGET=..] Build skill(s)"
	@echo "  make package [SKILL=gua|llm|...|all] [TARGET=..] Package skill(s) into dist/*.zip"
	@echo "  make deploy  SKILL=gua [SERVER_URL=http://127.0.0.1:37890] [ADMIN_TOKEN=...]"
	@echo "  make deploy  SKILL=gua DEPLOY_DIR=/path/skills [SSH_HOST=user@ip] [RESTART_CMD='...']"
	@echo "  make test    [SKILL=gua|llm|...|all]             Run tests & checks"
	@echo "  make release SKILL=gua [DRY_RUN=1]               Tag <skill>-v<ver> and push to trigger CI"
	@echo "  make clean                                       Remove dist/ and stage/"
	@echo ""
	@echo "Tip: Save SERVER_URL / ADMIN_TOKEN / DEPLOY_DIR / SSH_HOST in .env.deploy (gitignored)."

list:
	@$(SCRIPT) list

build:
	@TARGET="$(TARGET)" $(SCRIPT) build "$(SKILL)"

package:
	@TARGET="$(TARGET)" $(SCRIPT) package "$(SKILL)"

deploy:
	@TARGET="$(TARGET)" SERVER_URL="$(SERVER_URL)" ADMIN_TOKEN="$(ADMIN_TOKEN)" DEPLOY_DIR="$(DEPLOY_DIR)" SSH_HOST="$(SSH_HOST)" RESTART_CMD="$(RESTART_CMD)" $(SCRIPT) deploy "$(SKILL)"

test:
	@$(SCRIPT) test "$(SKILL)"

release:
	@DRY_RUN="$(DRY_RUN)" $(SCRIPT) release "$(SKILL)"

clean:
	@$(SCRIPT) clean
