# Use the server objects and link flags of a configured, built PostgreSQL 19
# source tree. Only the entry point is replaced. No postmaster is started.
ifndef TRIGGER_HOST_DIR
ifeq ($(PG_SRC),)
$(error set PG_SRC to the build directory of PostgreSQL 19)
endif
OUTPUT ?= pg-trigger-host
.PHONY: all
all:
	$(MAKE) -C "$(PG_SRC)/src/backend" -f Makefile -f "$(CURDIR)/Makefile" \
		TRIGGER_HOST_DIR="$(CURDIR)" HOST_OUTPUT="$(abspath $(OUTPUT))" pg-trigger-host
else
.PHONY: pg-trigger-host
pg-trigger-host: $(OBJS)
	$(CC) $(CPPFLAGS) $(CFLAGS) "$(TRIGGER_HOST_DIR)/host.c" "$(TRIGGER_HOST_DIR)/tuple.c" "$(TRIGGER_HOST_DIR)/catalog.c" \
		$(call expand_subsys,$^) $(LDFLAGS) -Wl,--wrap=main,--wrap=SearchSysCache1,--wrap=SearchSysCache2,--wrap=ReleaseSysCache $(LIBS) -o "$(HOST_OUTPUT)"
endif
