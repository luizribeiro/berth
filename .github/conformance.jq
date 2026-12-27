"## \(.backend) · \(.accelerator // "simulation") · \(.arch)",
"",
"| Capability | Check | Result | Case |",
"| --- | --- | --- | --- |",
(.results
 | map(select(.kind != "mapping" or .status != "passed") | .cap = (.shows[] // "—"))
 | sort_by(.cap, .kind, .name)[]
 | "| `\(.cap)` | \(.kind) | \(.status) | `\(.name)` |")
