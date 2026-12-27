---
title: Reference
description: Look up CLI flags, daemon commands, VM settings, manifest fields, NixOS options and HTTP endpoints.
---

## Commands

Browse [`berth` commands](/docs/reference/cli/) or jump to [`vm create`](/docs/reference/cli/vm/create/), [`vm set`](/docs/reference/cli/vm/set/) or [`apply diff`](/docs/reference/cli/apply/diff/). The command pages come from the CLI's built-in help. Run `berth vm create --help` to check your installed version.

For the terminal dashboard, see [Roostop](/docs/roostop/) or run `berthtop --help`.

For the service itself, see [`berthd` commands](/docs/daemon/).

## Configuration

| If you're editing… | Look up… |
| --- | --- |
| A VM for `berth vm create --file` | [VM spec](/docs/reference/manifest/types/#vmspec) |
| A file for `berth apply` | [Manifest fields](/docs/reference/manifest/) and [nested types](/docs/reference/manifest/types/) |
| A NixOS host | [NixOS module options](/docs/reference/nixos/) |

## HTTP API

[Make a request over the local socket](/docs/api/), [browse endpoints](/docs/reference/api/) or [download the OpenAPI document](/openapi.json).
