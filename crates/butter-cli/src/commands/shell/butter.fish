# butter shell integration for fish. It makes `butter w cd NAME` change to a
# workspace's directory.
function butter --wraps butter
    if test (count $argv) -ge 2; and contains -- $argv[1] w workspace; and test $argv[2] = cd
        set -l dir (command butter workspace path $argv[3..-1]); or return
        cd -- $dir
    else
        command butter $argv
    end
end
