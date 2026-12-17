# butter shell integration for nushell. It makes `butter w cd NAME` change to
# a workspace's directory.
def --env --wrapped butter [...args] {
    let is_cd = ($args | length) == 3 and ($args.0 in [w workspace]) and $args.1 == cd
    if $is_cd and not ($args.2 | str starts-with "-") {
        let dir = (^butter workspace path -- $args.2)
        cd $dir
    } else {
        ^butter ...$args
    }
}
