# Fiscenvo-ASP shortcuts (Docker required; see README.md).
.PHONY: quickstart dev cluster test test-pgbouncer check-client chaos upgrade-test bench micro-bench interop interop-phoss interop-edelivery official pint-diff keda-kind bench-hosts prod down lint

quickstart:            ## dev PKI + secrets, build, start the dev stack, a sample invoice end to end, a demo partner and sandbox company
	scripts/quickstart.sh

dev:                   ## start the dev stack (one process with every service, PostgreSQL, MinIO, fake corner 5)
	scripts/dev-setup.sh >/dev/null
	docker compose --env-file secrets/.env.dev --profile dev up -d --build

cluster:               ## start the scaled services: 2x api, 2x ap, 1x smp, 3x worker, PostgreSQL, MinIO
	scripts/dev-setup.sh >/dev/null
	ASP_ENV_FILE=secrets/.env.cluster docker compose -p fiscenvo-asp-cluster --env-file secrets/.env.cluster --profile cluster up -d --build

test:                  ## every suite with throw-away PostgreSQL and MinIO containers
	scripts/test.sh

test-pgbouncer:        ## every suite through PgBouncer in transaction-pooling mode
	TEST_PGBOUNCER=1 scripts/test.sh

check-client:          ## the TypeScript and Python clients of docs/API.md, generated from the API description and tried
	scripts/check-client.sh

chaos:                 ## outages with real containers: PostgreSQL killed, frozen, its disk full; lost packets (needs sch_netem)
	scripts/chaos.sh

upgrade-test:          ## nodes replaced one by one under load, from the last release to this build and back
	scripts/upgrade-test.sh

keda-kind:             ## KEDA scales the workers out under a backlog and back in, on a local kind cluster
	scripts/keda-kind.sh

bench-hosts:           ## end to end on 1, 2, 3 simulated hosts (or real servers: DOCKER_HOSTS, see the script)
	scripts/bench-hosts.sh

bench:                 ## the cluster benchmark (1..3 workers) and the micro-benchmarks of crates/peppol (docs/BENCHMARK.md)
	scripts/bench-cluster.sh
	cargo bench -p peppol -j 3

micro-bench:
	cargo bench -p peppol -j 3

interop:               ## AS4 interop with Oxalis-NG in Docker, both directions
	tests/interop/oxalis-env.sh up
	cargo test -p peppol --test interop_oxalis -- --ignored; status=$$?; \
	  cargo test -p fiscenvo-asp --test interop_oxalis_inbound -- --ignored; status=$$((status + $$?)); \
	  tests/interop/oxalis-env.sh down; exit $$status

interop-phoss:         ## Peppol AS4 interop with phoss AP (phase4) in Docker, both directions
	tests/interop/phoss-env.sh up
	cargo test -p fiscenvo-asp --test interop_phoss -- --ignored; status=$$?; tests/interop/phoss-env.sh down; exit $$status

interop-edelivery:     ## eDelivery AS4 interop with Domibus (each key reference; signed only) and phase4 in Docker, both directions
	status=0; for v in IssuerSerial,true SKIKeyIdentifier,true DirectReference,true IssuerSerial,false; do \
	  KEY_REFERENCE=$${v%,*} ENCRYPTION=$${v#*,} tests/interop/domibus-env.sh up && \
	  cargo test -p fiscenvo-asp --test interop_domibus -- --ignored || status=1; done; \
	  tests/interop/phase4-env.sh up && cargo test -p fiscenvo-asp --test interop_phase4 -- --ignored || status=1; \
	  tests/interop/domibus-env.sh down; tests/interop/phase4-env.sh down; exit $$status

pint-diff:            ## compare the generated PINT AE corpus with both pinned releases
	cargo test -p fiscenvo-asp -j 3 --test pint_differential -- --ignored --test-threads=3 --nocapture

official:              ## the official artefacts of every specification against ours (needs Java, xmllint; some tests DATABASE_URL_TEST)
	cargo test -p fiscenvo-asp -j 3 --test official --test json_documents --test official_rules --test testbed -- --ignored

prod:                  ## the production profile: real secrets only (ASP_PROD_ENV_FILE, ASP_SECRETS_DIR, ASP_IMAGE)
	docker compose --profile prod up -d

lint:
	cargo fmt --all --check
	cargo clippy --workspace --all-targets -j 3 -- -D warnings

down:                  ## stop the dev and cluster stacks and remove their containers and volumes
	-docker compose -p $${PROJECT:-fiscenvo-asp} --env-file secrets/.env.dev --profile dev down -v --remove-orphans
	-ASP_ENV_FILE=secrets/.env.cluster docker compose -p fiscenvo-asp-cluster --env-file secrets/.env.cluster --profile cluster down -v --remove-orphans
