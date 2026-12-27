---
title: Connections
description: Choose a local instance or a fleet context, log in with a registered key and set up a relay.
---

On the [administrator's laptop](/docs/fleet/#log-in-on-a-laptop), `home` is a saved connection to the fleet. It includes the user, a reference to the signing key and ways to reach the nodes. Local clients can also talk to a daemon on the same machine through a Unix socket.

## Switch destinations

In a new terminal, [open a CLI shell](/docs/installation/#manage-an-existing-fleet) and check the destination before making changes.

```sh
unset BERTH_CONTEXT BERTH_INSTANCE BERTH_RELAY_ONLY
berth context list
berth context use home
berth whoami
berth fleet status
```

The star in `context list` marks the current context. To switch to another saved fleet, run `berth context use` with its name. Switch back to `home` for these guides.

On **attic**, which has both a local instance and a fleet login, try each for a single command. Compare the identities in the replies.

```sh
berth --instance default whoami
berth --context home whoami
```

An explicit choice overrides the environment. Without one, the CLI uses the first available destination in this order.

1. The context named by `BERTH_CONTEXT`.
2. Inside a guest, the host's [restricted connection](/docs/grants/), if present.
3. The local user instance named by `BERTH_INSTANCE`.
4. The current saved context.
5. The local system daemon.

## Log in with a registered key

Skip this step on an enrolled laptop. A **fleet address** identifies the fleet and contains a node's identity and contact details. It grants no permissions. If a node moves, get a fresh address from a trusted administrator or the node's console.

An administrator can print an address for `attic` with `berth --context home --via attic fleet address`. On a computer with no login for that fleet, use this method only if the fleet already has your device's public key. Replace `ADDRESS` with the complete output, `alice` with the registered user and `device.pem` with the matching private key file.

```sh
berth login --at ADDRESS --user alice --device-key device.pem --name home
berth --context home whoami
```

Login stores a copy of the private key. For a new device, [use a device invite](/docs/fleet/#log-in-on-a-laptop) so it gets its own key.

## Set up a relay

Skip this section if direct UDP connections work. A **relay** carries encrypted traffic when a device or node can't reach its peer directly. It can see which endpoints communicate and delay traffic. It gets no permission to manage guests.

The **listener** accepts connections on a machine. The **fleet listing** tells clients where to connect. You'll set up both on the example fleet from the administrator's laptop. Keep direct access while testing.

### Start the listener

Run `berth fleet relay list` and `berth node settings attic` first. This example assumes no existing relay. Arrange a DNS name that resolves to `attic` and allow the laptop and both nodes to reach TCP port 8443. Put a trusted TLS certificate chain for that name and its private key on **attic**, readable by the relay process. Use absolute paths and keep the key private.

On the **laptop**, use the JSON tool `jq` in a fresh working directory. Replace the bind address with the address of `attic`, and substitute your URL and file paths. The `--file` option replaces all node settings, so start with the current `spec` and change only `relay`. Avoid concurrent edits.

```sh
berth node settings attic -o json | jq '.spec | .relay = {
  "bind": "192.0.2.10:8443",
  "url": "https://relay.example.org:8443",
  "tls": {"files": {
    "cert": "/etc/berth/relay/fullchain.pem",
    "key": "/etc/berth/relay/key.pem"
  }}
}' > with-relay.json
berth node settings attic --file with-relay.json --dry-run
```

Check the preview preserves the other settings. Apply it and check `status.relayProblem` directly on the listener node.

```sh
berth node settings attic --file with-relay.json
berth --via attic node show attic -o json
```

### Advertise and test

Use exactly the same URL as the listener. If clients need help resolving the name, add `--host-hint` with the relay's IP address. Refresh the laptop's context over the direct route with `fleet status`, then force the CLI to use only relays.

```sh
berth fleet relay set main --node attic --url https://relay.example.org:8443
berth fleet relay show main
berth fleet status
berth --relay-only node list
```

With this single relay, a successful list confirms the laptop reached an entry node through `main`. The `PATH` column describes how that entry node reaches its peers.

### Retire a relay

First verify that all clients and nodes have a direct route or a tested second relay. Disable the listing with `berth fleet relay set main --disabled true`. Refresh contexts with `berth fleet status` and test access again. To restore the listing, set `--disabled false`.

Once the other route works, delete the listing and stop the listener by clearing `relay` in the current settings.

```sh
berth fleet relay delete main
berth fleet relay list
berth node settings attic -o json | jq '.spec | .relay = null' > without-relay.json
berth node settings attic --file without-relay.json
berth node settings attic
berth node list
```

Check that `main` is gone, the relay setting is clear and both nodes still answer. Close the unused firewall port.

## Leave a fleet on this computer

Keep `home` for the remaining guides. When finished, `berth logout home` deletes the local context and its managed device key. Separate key files, including the original file supplied at login, survive. Use `berth logout home --revoke` to have the fleet reject that key as well. For a missing computer, [revoke from another device](/docs/recovery/#withdraw-access).

Next, [follow a request through the fleet](/docs/architecture/).
