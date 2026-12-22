# Sourced by scripts that need a Linux machine with a package manager: a
# throwaway Alpine VM, from an image built for the occasion and removed on
# exit, so no Alpine image has to be installed. Needs $P.
#
#   . scripts/alpine-machine.sh
#   alpine_machine --net nat --mem 2048    # sets $id
#
# KEEP=1 leaves the VM and its image afterwards, for looking at failures.
machine_image="build-alpine-$$"
alpine_machine() {
  sh scripts/mk-image.sh "$machine_image" alpine >/dev/null || exit 1
  trap end_machine EXIT
  id=$($P create --image "$machine_image" "$@") || exit 1
  echo "build machine: $id"
}
end_machine() {
  if [ -n "$KEEP" ]; then echo "kept: VM $id, image $machine_image"; return; fi
  [ -z "$id" ] || $P destroy "$id"
  $P rmi "$machine_image" >/dev/null
}
