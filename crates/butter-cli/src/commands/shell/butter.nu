# butter shell integration for nushell. It makes `butter w cd NAME` change to
# a workspace's directory.
def --env --wrapped butter [...args] {
    if ($args | length) >= 2 and ($args.0 in [w workspace]) and $args.1 == cd {
        let dir = (^butter workspace path ...($args | skip 2))
        cd $dir
    } else {
        ^butter ...$args
    }
}
