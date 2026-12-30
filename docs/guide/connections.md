---
title: Connections
description: Choose your own node, the system service or a fleet, log in with a registered key and set up a relay.
---

A context says where the CLI connects and as whom.

| Context | Connects to |
| --- | --- |
| `local` | The node you run under your own account on this computer |
| `system` | The Roost system service on this computer. Linux only |
| A saved fleet, such as `home` | The fleet's nodes, as the user and key from your login |

The `home` context on [your laptop](/docs/fleet/#log-in-on-a-laptop) records your user, a reference to your signing key and how to reach the nodes. `local` and `system` use a daemon's Unix socket on this computer.

`local` and `system` always mean this computer, so `login` and `fleet init` can't give a fleet either name. To replace an invalid saved selection, run `roost context use NAME`.

If Roost reports a conflicting file such as `contexts/local.toml`, move it out of the contexts directory. Any saved selection of `local` now points to this computer. Log in under a different name and run `roost context use NAME` to select the fleet.

## Install just the CLI

To manage an existing fleet from x86_64 or ARM64 Linux or an Apple silicon Mac, use [Nix](https://nixos.org/download/) with [flakes enabled](https://wiki.nixos.org/wiki/Flakes). From the [Roost source checkout](/releases/), open a shell with the CLI and Roostop.

```sh
nix shell .#roost
```

Ask [a fleet administrator](/docs/fleet/#log-in-on-a-laptop) to send you a single-use device invite privately. Run `roost login -` and paste the invite at the prompt. On a fresh device, login saves the connection as `home` and selects it. Run `roost --context home node list` to check your access.

## Switch destinations

Check the destination before making changes. To select the saved fleet named `home`, clear any overrides in your terminal first.

```sh
unset ROOST_CONTEXT ROOST_INSTANCE ROOST_RELAY_ONLY
roost context list
roost context use home
roost context show home
roost whoami
roost fleet status
```

`roost context list` marks the destination your next command will use and says how it was chosen, including by a flag or variable. It doesn't contact a node. Run `roost context use NAME` to switch. Keep `home` for these guides.

The first destination you set up becomes the default, whether you start your own node, log in or run `fleet init`. A system service that you already use on this computer counts too. After that, login and `init` keep your selection and only `roost context use` switches it. If you log out of the current fleet, commands fail until you select another context. They don't fall back to a different one.

A context picks who you are and where you connect. In a fleet, `--via` picks the node you enter through. `--on`, or [placement](/docs/placement/), picks where a VM runs.

On `attic`, compare the identities you get through your own node and through your fleet login.

```sh
roost --context local whoami
roost --context home whoami
```

As `local` you're that node's local administrator. On the home node, changes made this way can affect the whole fleet, so check the selection before you make any.

An explicit `--context` or `--instance` overrides the environment. Without either flag, the CLI uses the first available destination in this order.

1. The context named by `ROOST_CONTEXT`.
2. Inside a guest, the host's [restricted connection](/docs/grants/), if present.
3. The local user instance named by `ROOST_INSTANCE`.
4. The current saved context.
5. The system service on Linux, or your `default` user instance on macOS.

The CLI and [Roostop](/docs/roostop/) read `ROOST_CONTEXT` and `ROOST_INSTANCE` only when neither flag is given. For example, setting `ROOST_INSTANCE=default` selects the local default instance. Relay settings are independent; `ROOST_RELAY_ONLY` selects relay-only connections.

## Log in with a registered key

Skip this step on the laptop you already enrolled. Roost saves one context per fleet on each device.

If the fleet already has this device's public key, you can log in with its matching private key and a fleet address. The address identifies the fleet and tells the CLI how to reach one node. It grants no permissions.

Ask a trusted administrator for the output of `roost --context home --via attic fleet address`. Get a fresh address if the node moves. Substitute the full output for `ADDRESS` and use your registered user and key file.

```sh
roost login --at ADDRESS --user alice --device-key device.pem --name home
roost --context home whoami
```

Login stores a copy of the private key. For a new device, [use a device invite](/docs/fleet/#log-in-on-a-laptop) so it gets its own key.

## Set up a relay

If direct UDP connections fail, a relay can carry the encrypted traffic. It can see which endpoints communicate and delay traffic, but has no permission to manage guests.

Start a listener on `attic` and advertise its URL to the fleet. Keep direct access while testing from your laptop.

### Start the listener

Check `roost fleet relay list` and `roost node settings attic` for existing relays before adding one. Point a DNS name at `attic` and allow the laptop and both nodes to reach TCP port 8443. On `attic`, give the relay process read access to a trusted TLS certificate chain for that name and its private key.

On the laptop, use `jq` in a fresh directory. Substitute the address of `attic`, your URL and absolute paths on the host. `--file` replaces all node settings, so edit only `relay` in the latest `spec` and avoid concurrent changes.

```sh
roost node settings attic -o json | jq '.spec | .relay = {
  "bind": "192.0.2.10:8443",
  "url": "https://relay.example.org:8443",
  "tls": {"files": {
    "cert": "/etc/roost/relay/fullchain.pem",
    "key": "/etc/roost/relay/key.pem"
  }}
}' > with-relay.json
roost node settings attic --file with-relay.json --dry-run
```

Check the preview preserves the other settings. Apply it and check `status.relayProblem` directly on the listener node.

```sh
roost node settings attic --file with-relay.json
roost --via attic node show attic -o json
```

### Advertise and test

Use exactly the same URL as the listener. If clients need help resolving the name, add `--host-hint` with the relay's IP address. Refresh the laptop's context over the direct route with `fleet status`, then force the CLI to use only relays.

```sh
roost fleet relay set main --node attic --url https://relay.example.org:8443
roost fleet relay show main
roost fleet status
roost --relay-only node list
```

If `main` is the only relay, a successful list confirms the laptop reached a node through it. `PATH` shows how that node reaches its peers.

### Retire a relay

First verify that all clients and nodes have a direct route or a tested second relay. Disable the listing with `roost fleet relay set main --disabled true`. Refresh contexts with `roost fleet status` and test access again. To restore the listing, set `--disabled false`.

Once the other route works, delete the listing and stop the listener by clearing `relay` in the current settings.

```sh
roost fleet relay delete main
roost fleet relay list
roost node settings attic -o json | jq '.spec | .relay = null' > without-relay.json
roost node settings attic --file without-relay.json
roost node settings attic
roost node list
```

Check that `main` is gone, the relay setting is clear and both nodes still answer. Close the unused firewall port.

## Leave a fleet on this computer

Keep `home` for now. `roost logout home` deletes the local context and its managed device key. Separate key files survive, including any original you supplied at login. Add `--revoke` to have the fleet reject the key too. For a missing computer, [revoke from another device](/docs/recovery/#withdraw-access).
