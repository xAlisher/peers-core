# peers_core

The **Peers chat core** for Logos Basecamp: a fork of
[`logos-co/logos-chat-module`](https://github.com/logos-co/logos-chat-module) 0.2.2, built on
[`peers-libchat`](https://github.com/xAlisher/peers-libchat) instead of upstream `libchat`.

## Why this fork exists

Peers Android does not speak upstream libchat's wire format, so **nothing built on upstream can
talk to it**. The divergence is structural, not cosmetic:

| | upstream libchat | Peers (this fork) |
|---|---|---|
| Conversation addressing | `hex(group_id)` in the clear | opaque **`route_tag`** derived from a per-conversation secret |
| Payload | MLS framing, unsealed | **outer-encrypted** ("sealed envelope") |
| Group context | — | carries **`GROUP_SECRET` (0xFF02)** — random, epoch-stable |
| Leaf capabilities | `[ApplicationId, LastResort, 0xFF01]` | additionally **`0xFF02`** |

That last row is why an upstream-built client cannot even be *added* to a Peers conversation. MLS
requires every group-context extension to be advertised in each member's leaf capabilities, so
Peers Android rejects it with:

```
create_conversation failed: generic: The capabilities of the add proposal are
insufficient for this group.
```

Fixing only the capabilities would let the group form and then fail at the envelope, because the
route_tag and outer key derive from the same secret. **The only coherent fix is to build both
clients from one core** — which is this repo.

Full investigation, including the two hypotheses that were checked and ruled out (the delivery node
and the XWING ciphersuite): `xAlisher/peers-basecamp` issue #59 and its ADR 0004/0007.

## What changed from upstream `logos-chat-module`

1. **Dependencies point at `peers-libchat`** (`logos-generic-chat`, `libchat`, `logos-account`)
   instead of `logos-messaging/libchat`.
2. **Renamed `chat_module` → `peers_core`** throughout: module name, lidl module, plugin name, the
   generated trait (`PeersCoreModule`). The rename is deliberate — this core is *not* a drop-in
   `chat_module`, it speaks a different wire format, and giving it the same name would invite
   someone to install it as one.
3. Version is `0.2.2-peers.1`: upstream's version, plus our revision.

Nothing else. The lidl contract, the module logic and the delivery bootstrap are upstream's.

## Consequence, stated plainly

`peers_core` interoperates with **Peers Android**, and **not** with stock Basecamp `chat_ui` /
`chat_module`. That is the intended trade: the goal is one Peers network across phone and desktop.

## Keeping up with upstream

Both forks are structured to be **rebased forward**, not left to rot:

- `peers-libchat` keeps the Peers delta as commits on top of an upstream pin
  (branch `peers`, with `upstream-base` marking the pin). To adopt a newer upstream: rebase `peers`
  onto the new upstream rev, resolve, re-run the checks.
- This repo then bumps the three `rev = …` pins in `rust-lib/Cargo.toml` to the rebased libchat
  commit and regenerates `Cargo.lock`.

The maintenance loop is written up in
`xAlisher/peers-basecamp` → `docs/FORK-MAINTENANCE.md`, and as a Basecamp skill so agents find it
before re-deriving any of this.

## Build

```bash
nix build .#packages.x86_64-linux.default --accept-flake-config
```

`--accept-flake-config` enables the Logos binary cache; without it the whole Rust/Nim chain builds
from source.

Regenerating the lock after a dependency bump needs the SDK staged first:

```bash
nix run .#generate --accept-flake-config
cd rust-lib && cargo generate-lockfile
```

## Licence

Inherits upstream's dual Apache-2.0 / MIT.
