<p align="center">
  <a href="https://proofstorm.com/">
    <img src="crates/proofstorm-web/assets/proofstorm-logo.svg" width="44" height="51" alt="">
    &nbsp;
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="crates/proofstorm-web/assets/proofstorm-word-mark-on-dark.svg">
      <img src="crates/proofstorm-web/assets/proofstorm-word-mark.svg" width="240" height="44" alt="Proofstorm">
    </picture>
  </a>
</p>
<p align="center">Dynamic test environments for Bitcoin, Lightning &amp; Cashu.</p>
<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#supported-environments">Environments</a> ·
  <a href="#components">Components</a> ·
  <a href="#development">Development</a>
</p>

Proofstorm allows any coding agent to build regtest networks on the fly,
and drive them through native CLIs. Proofstorm runs the services in a private local Kubernetes
runtime with an optional web GUI for viewing your networks.

**Alpha:** for local development and disposable test data—not production or real funds.

The CLI is `storm`; `proofstorm` also works. The short command is skipped if it
conflicts with an existing executable.

## Quick start

Get the current public release from [proofstorm.com](https://proofstorm.com/).

On **Linux x86-64**, install Docker Engine with Buildx and make sure
`docker info` works as your normal user. Then:

```sh
curl -fsSL https://proofstorm.com/install | sh
export PATH="$HOME/.local/bin:$PATH"
storm setup
storm doctor
```

From your desired directory, launch an installed, authenticated coding agent:

```sh
storm agent open codex
storm agent open opencode
storm agent open claude
```

Prompt the agent to build your desired regtest, or use it alongside regular reviews and scans
to build and test proofs of concept.

Prefer a browser? Run `storm gui`. It opens your default browser and offers
launch buttons for detected native apps on macOS. Add `--desktop` to an `agent open`
command to launch a native app instead of its CLI.

The GUI listens on 127.0.0.1:7867, so only this machine can open it (another free
port if a program already holds 7867). To view it from other machines, start it on
another address. Proofstorm keeps the address for later starts:

```sh
storm gui start --listen 0.0.0.0:7867
```

There is no sign-in: anyone who can reach that address sees your cells. Expose it
the way you would any dev tool, behind your own firewall, VPN or reverse proxy.
Other machines get a viewer. Agent launch, the folder picker and local connections
work only in a browser on the machine running Proofstorm, opened at localhost. So
listen on all addresses (`0.0.0.0` or `[::]`): a single LAN address has no
localhost, and every browser, this machine's too, gets the viewer there.
Serve the GUI at the root of a host or port; a sub-path such as `/proofstorm/`
doesn't work.

To free resources while keeping your cells for later:

```sh
storm stop
storm start
```

## Supported environments

| Host | Public installer | Status |
| --- | --- | --- |
| Linux x86-64 / AMD64 | Available | Docker Engine + Buildx required |
| macOS Apple Silicon / ARM64 | Available | Docker Desktop required |


## Components

The built-in catalog includes the following components and integrations.
Agents can read the installed catalog for exact versions, configuration, and
compatibility details.

| Component | Catalog ID | Integration |
| --- | --- | --- |
| Bitcoin Core | `bitcoin-core` | Regtest chain, RPC, persistent state |
| LND | `lnd` | Lightning, BOLT11 |
| Core Lightning | `cln` | Lightning, BOLT11 |
| LDK Server | `ldk-server` | Experimental standalone Lightning node and native CLI |
| CDK mint | `cdk` | Linked LND / CLN / gRPC processor or embedded LDK Node (BOLT11 / BOLT12), optional embedded BDK on-chain; SQLite / PostgreSQL; optional NUT-21 / NUT-22 auth |
| CDK LDK Server processor | `cdk-ldk-server-processor` | Experimental gRPC BOLT11 / BOLT12 backend for CDK and Nutshell candidates |
| CDK Bark processor | `cdk-bark-processor` | Experimental AMD64/ARM64: persistent Bark wallet and gRPC backend for CDK and Nutshell candidates, advertising bolt11, onchain and arkoor in sat (each selectable) |
| Bark server | `bark-server` | Experimental AMD64/ARM64: Ark server backed by PostgreSQL and CLN/hold |
| CLN with hold | `cln-hold` | Experimental AMD64/ARM64: Core Lightning with the hold-invoice plugin |
| CDK Spark processor | `cdk-spark-processor` | Experimental AMD64/ARM64: gRPC BOLT11/sat backend for CDK, settling through a Spark SSP; melts carry no preimage |
| Spark operators | `spark-operators` | Experimental AMD64/ARM64: regtest Spark operator federation (FROST signers) backed by PostgreSQL |
| open-ssp | `open-ssp` | Experimental AMD64/ARM64: Spark Service Provider settling Lightning through LDK Server `0.1.0-762bc47` |
| Nutshell mint | `nutshell` | LND / CLN; candidate builds may use a gRPC processor instead; Redis cache; 0.21.0 supports NUT-21 / NUT-22 auth |
| Nutshell wallet | `nutshell-wallet` | Persistent Cashu wallet |
| CDK CLI wallet | `cdk-cli-wallet` | Cashu wallet CLI |
| Coco daemon | `cocod-wallet` | Experimental Cashu wallet |
| PostgreSQL | `postgresql` | Persistent database |
| Redis | `redis` | Ephemeral cache |
| Keycloak | `keycloak` | Test OIDC provider |
| Workspace | `workspace` | Custom scripts, files and services |


### Mint authentication

Enable CDK NUT-21/22 authentication with an `authentication_backend` link from
`cdk` to `keycloak` (binding `type: authentication`, `protocol: oidc`). Keycloak
needs a primary `database_backend` link to PostgreSQL. Set
`auth_max_blind_tokens` on the mint to limit each blind-token issuance request
(default 50). Endpoint protection follows CDK's upstream defaults.

With SQLite primary storage, CDK stores authentication locally too; omit an
authentication database link. With PostgreSQL primary storage, add a second
`database_backend` link with `role: authentication`. Both links can target the
same PostgreSQL component: Proofstorm creates separate databases, named from
the mint component ID and link role. An optional `database` binding field
chooses an explicit database name. SQLite primary storage with a PostgreSQL auth
link is rejected because CDK ignores that combination.

Use native `cdk-cli` login and blind-auth commands through component execution
for wallet testing. Typed wallet operations against protected mints are not yet
supported.

Nutshell 0.21.0 and 0.22.1 use the same Keycloak link. Its auth store defaults to SQLite;
an optional `database_backend` link with `role: authentication` selects
PostgreSQL independently of primary storage. Its issuance settings are
`auth_max_blind_tokens` (default 100) and `auth_rate_limit_per_minute` (default
5). Nutshell 0.20.3 authentication remains unsupported.

## Resource caps

Proofstorm doesn't size your cells. It sets generous ceilings, and you can move or remove
each one. Caps use one shape, `{cpu, memory}: {request, limit}`, wherever they appear.

A component's `resources` apply to its main container:

```yaml
components:
  - id: wallet-nut
    resources: { cpu: { limit: none }, memory: { limit: 2Gi } }
```

A cell's `policy.resources.defaults` covers what its components don't set. An optional
`quota` caps the cell's totals; without one there's no quota.

```yaml
policy:
  resources:
    defaults:
      cpu: { request: 100m }
      memory: { request: 128Mi, limit: 512Mi }
    quota: { cpu: "20", memory: 64Gi, pods: 500, volumes: 50 }
```

The quota counts every pod and volume claim in the cell's namespace: one pod per
component, Proofstorm's protocol prober, and each running action (exec, forensics,
probes). Kubernetes refuses a pod over quota, so a plan whose quota can't hold its
components, the prober and one action at the cell's default requests is refused.

Each value comes from the first of these that sets it:
1. the component's `resources`;
2. the component's own defaults (Keycloak, Redis and Workspace have them);
3. the cell's `policy.resources.defaults`;
4. Proofstorm's defaults: 100m CPU and 128Mi memory requested, a 512Mi memory limit, and
   no CPU limit.

`none` removes a limit. The environment's `resources` section (`environment_read` over MCP)
shows each container's effective values.

The controller and cluster settings live in `runtime.toml` in the installation home. Only
the CLI changes them, never an agent:

```sh
storm config                                  # each setting: value, default and source
storm config set controller.cpu.limit=4 cluster.agents=3
storm config unset controller.cpu.limit       # back to the default
storm setup                                   # applies the file
```

A controller setting restarts the controller once. `cluster.agents` and
`cluster.max_pods_per_node` apply when the cluster is created, so changing them needs
`storm setup --recreate`, which deletes all cells.

## Updates

```sh
storm update --check
storm update
```

Follow the reported steps to refresh the runtime and reconnect agents; the command only installs files.
A release that changes the bundled Kubernetes version asks you to run
`storm setup --recreate`, which deletes all cells and starts a fresh runtime.

## Development

Contributors also need Rust and just. Docker is required for the runtime in both
development and installed releases.

```sh
just check-quick        # Formatting, shell checks, and command-dispatch tests
just check             # Also runs Rust lints and hermetic tests
just dev               # Builds the checkout and enters its private dev shell
storm setup
storm gui
```

Development uses the same `storm` commands as a release. The difference is
where its binaries and controller come from: your checkout instead of a download.
State stays under `.proofstorm-dev/`, separate from an installed release.

Use `just dev-build` to rebuild, `just web-dev` to watch GUI assets, and `exit` to
leave the dev shell. See [development](scripts/DEVELOPMENT.md),
[check prerequisites](scripts/CHECKS.md), [releases](scripts/RELEASING.md), and
[macOS release work](release/macos.md).

## License

[MIT](LICENSE).
