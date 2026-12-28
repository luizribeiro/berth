"## \(.backend) · \(.accelerator // "simulation") · \(.arch)",
"",
"| Feature | Check | Result | Case |",
"| --- | --- | --- | --- |",
(.results
 | map(select(.kind != "mapping" or .status != "passed")
       | .cap = ((.shows[], (.refuses[] | "refuses " + .)) // "—"))
 | sort_by(.cap, .kind, .name)[]
 | "| `\(.cap)` | \(.kind) | \(.status) | `\(.name)` |")
