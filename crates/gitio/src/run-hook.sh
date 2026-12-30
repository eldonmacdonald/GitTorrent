
# GitTorrent made this file, and replaces it when needed. In repos that it shared
# or cloned, git runs this in place of every hook. It hides the time of new
# commits, then runs your own hook. Yours stay where they are, and you can add
# more there, such as in the repo's folder .git/hooks.

name=${0##*/}
case $name in
post-commit | post-merge | post-applypatch)
    [ -x "$program" ] || program=gittorrent
    "$program" hook "$name" "$@" </dev/null
    # These mean that it couldn't be run.
    case $? in 126 | 127)
        echo "warning: the time of this commit isn't hidden, because gittorrent isn't installed any more" >&2
        ;;
    esac
    ;;
esac

# Git uses the last of these folders. Without GitTorrent, that would be the last
# one that isn't this script's own.
hooks=
while IFS= read -r dir; do
    [ "$dir" = "${0%/*}" ] || hooks=$dir
done <<EOF
$(git config --type=path --get-all core.hooksPath)
EOF
[ -n "$hooks" ] || hooks=$(git rev-parse --git-common-dir)/hooks
if [ -f "$hooks/$name" ] && [ -x "$hooks/$name" ]; then
    exec "$hooks/$name" "$@"
fi

# Without this hook, git itself updates the files. With it, that is up to the hook.
if [ "$name" = push-to-checkout ]; then
    git update-index -q --ignore-submodules --refresh &&
        git diff-files --quiet --ignore-submodules -- &&
        git diff-index --quiet --cached --ignore-submodules HEAD -- &&
        git read-tree -u -m "$1"
fi
