# The packages are next to this script, on the disk that berth sets up new virtual machines with.
# Seconds. The boot waits meanwhile, and the next one tries again.
patience=10

get() { package=$(dirname "$0")/agent.$1; }

# `berth vm console` shows it to somebody who wonders why there is no agent. /dev/console is only one
# of the consoles, and not the serial one in every image.
say() {
  echo "berth: $*"
  read -r consoles </sys/class/tty/console/active
  for console in $consoles; do
    echo "berth: $*" >"/dev/$console"
  done 2>/dev/null
}
