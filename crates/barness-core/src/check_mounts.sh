script=$1
shift
while [ $# -gt 0 ]; do
  mounted=$(/usr/bin/stat --format=%d:%i -- "$1" 2>/dev/null)
  if [ -n "$mounted" ] && [ "$mounted" != "$2" ]; then
    echo "the skill folder $1 was replaced while this command started, so it did not run" >&2
    exit 1
  fi
  shift 2
done
exec bash -c "$script"
