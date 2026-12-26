# Keeps in $RUNTIME_DIRECTORY/node.json what the node says about itself, for as long as it answers.
file=$RUNTIME_DIRECTORY/node.json
while :; do
  pause=5
  if fleet=$(berth --output json fleet status) \
    && address=$(berth fleet address) \
    && node=$(berth --output json node show "$(jq --raw-output .node <<< "$fleet")"); then
    jq --null-input --argjson fleet "$fleet" --argjson node "$node" --arg address "$address" \
      '{ $fleet, $node, $address }' > "$file.new"
    mv "$file.new" "$file"
    # Little is left to change in a node that is in a fleet, and the audit log keeps every question.
    if jq --exit-status .claimed <<< "$fleet" > /dev/null; then
      pause=300
    fi
  else
    rm -f "$file"
  fi
  sleep "$pause"
done
