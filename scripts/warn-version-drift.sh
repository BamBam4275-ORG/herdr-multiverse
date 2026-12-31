# shellcheck shell=sh
# Unused by the current manifest; retained for old callers, removed next release.
# Sourced by the scripts behind plugin actions, with PLUGIN_ROOT and BIN set.
# `herdr plugin link` skips [[build]], so a linked checkout keeps running its
# old bin/multiverse after a pull. Herdr tells a script nothing about how the
# plugin was registered; a managed install never warns, because its build hook
# installs the manifest's version.
#
# Call as `warn_version_drift || :` so that it can never fail the action. It
# starts one process, `multiverse --version`. An action that runs several of
# these scripts sets MULTIVERSE_PLUGIN_VERSION_CHECKED for the later ones.
warn_version_drift() {
    [ -z "${MULTIVERSE_PLUGIN_VERSION_CHECKED:-}" ] || return 0
    [ -x "$BIN" ] && [ -r "$PLUGIN_ROOT/herdr-plugin.toml" ] || return 0
    manifest_version=
    while IFS= read -r manifest_line; do
        case $manifest_line in
            version[\ =]*\"*\"*)
                manifest_version=${manifest_line#*\"}
                manifest_version=${manifest_version%%\"*}
                break
                ;;
        esac
    done <"$PLUGIN_ROOT/herdr-plugin.toml"
    [ -n "$manifest_version" ] || return 0
    # A binary that cannot report its version is the action's own error.
    binary_version=$("$BIN" --version </dev/null 2>/dev/null) || return 0
    [ -n "$binary_version" ] || return 0
    [ "$binary_version" != "multiverse $manifest_version" ] || return 0
    echo "multiverse plugin: warning: bin/multiverse reports \"$binary_version\", but herdr-plugin.toml is version $manifest_version; rebuild it and copy it to bin/ (docs/install.md, \"Local development\")" >&2
}
