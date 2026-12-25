# worktrunk shell integration for fish
#
# This is the full function definition, output by `{{ cmd }} config shell init fish`.
# It's sourced at runtime by the wrapper in ~/.config/fish/functions/{{ cmd }}.fish.

# Override {{ cmd }} command so it can change the parent shell's directory.
# WORKTRUNK_BIN can override the binary path (for testing dev builds).
function {{ cmd }}
    # `{{ cmd }} --source ...` runs {{ cmd }} through `cargo run` in the current checkout.
    # Only a leading --source is this wrapper's flag; every later argument
    # belongs to {{ cmd }} or to a command it runs.
    set -l use_source false
    if test "$argv[1]" = --source
        set use_source true
        set -e argv[1]
    end

    test -n "$WORKTRUNK_BIN"; or set -l WORKTRUNK_BIN (type -P {{ cmd }} 2>/dev/null)
    if test -z "$WORKTRUNK_BIN"
        echo "{{ cmd }}: command not found" >&2
        return 127
    end
    set -l cd_file (mktemp); or return

    # Older fish unwinds only the function that directly launched an interrupted
    # child. This boundary lets ordinary cleanup run before its caller continues.
    # Newer fish unwinds the whole input line; postexec owns cleanup in that case.
    set -l cleanup_function _{{ cmd }}_cleanup_(string replace -a / _ -- "$cd_file")
    set -l run_function "$cleanup_function"_run
    function $run_function
        command $argv
    end
    function $cleanup_function --on-event fish_postexec --inherit-variable cd_file --inherit-variable cleanup_function --inherit-variable run_function
        set -l cd_exit 0
        # cd file holds a raw path — read with fish builtin (no cat subprocess,
        # safe even if CWD was removed by worktree removal).
        if test -s "$cd_file"
            set -l target (string collect < "$cd_file")
            # `builtin cd` bypasses any user `cd` override (e.g. the zoxide.fish
            # plugin replaces `cd` with a query function that mishandles the `--`
            # separator). Matches the bash/zsh wrappers. (#3159)
            builtin cd -- "$target"
            set cd_exit $status
        end

        command rm -f "$cd_file"
        functions -e $cleanup_function $run_function
        return $cd_exit
    end

    if test $use_source = true
        $run_function env WORKTRUNK_DIRECTIVE_CD_FILE=$cd_file \
            cargo run --bin {{ cmd }} --quiet -- $argv
    else
        $run_function env WORKTRUNK_DIRECTIVE_CD_FILE=$cd_file \
            $WORKTRUNK_BIN $argv
    end
    set -l exit_code $status

    $cleanup_function
    set -l cd_exit $status
    if test $exit_code -eq 0
        set exit_code $cd_exit
    end
    return $exit_code
end

# Register completions, for a config.fish that only sources this script. Where
# fish has a completions/{{ cmd }}.fish to load, as `{{ cmd }} config shell install`
# writes, a second registration would run the completer twice per Tab.
set -l completion_file
for dir in $fish_complete_path
    test -e $dir/{{ cmd }}.fish; and set completion_file $dir/{{ cmd }}.fish
end
if test -z "$completion_file"
    # Loading the config again adds no second registration.
    complete --erase --command {{ cmd }}
    complete --keep-order --exclusive --command {{ cmd }} --arguments "(test -n \"\$WORKTRUNK_BIN\"; or set -l WORKTRUNK_BIN (type -P {{ cmd }} 2>/dev/null); and COMPLETE=fish \$WORKTRUNK_BIN -- (commandline --current-process --tokenize --cut-at-cursor) (commandline --current-token))"
end
