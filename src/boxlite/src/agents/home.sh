# Resolve the account inside the guest. An image name cannot tell us the UID.
if [ -z "${HOME:-}" ] && [ -r /etc/passwd ]; then
  boxlite_uid=$(id -u) || exit 78
  while IFS=: read -r _ _ account_uid _ _ account_home _; do
    [ "$account_uid" = "$boxlite_uid" ] || continue
    case "$account_home" in
      /*) export HOME="$account_home" ;;
    esac
    break
  done </etc/passwd
fi
