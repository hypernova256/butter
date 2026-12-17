# butter shell integration for bash and zsh. It makes `butter w cd NAME`
# change to a workspace's directory.
butter() {
    if [ "$#" -ge 2 ] && { [ "$1" = w ] || [ "$1" = workspace ]; } && [ "$2" = cd ]; then
        shift 2
        __butter_dir="$(command butter workspace path "$@")" || return
        cd -- "$__butter_dir" || return
        unset __butter_dir
    else
        command butter "$@"
    fi
}
