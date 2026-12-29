# Ubuntu 23.10 and later let only programs with an AppArmor profile create user namespaces, and
# WebKitGTK's sandbox, which renders this application's pages, is built from them. The profile
# restricts nothing: it gives the application a name and that one permission, as the profiles
# Ubuntu ships for its own WebKitGTK applications do (/etc/apparmor.d/epiphany).

abi <abi/4.0>,
include <tunables/global>

profile git-workbench /usr/bin/git-workbench flags=(unconfined) {
  userns,

  # Site-specific additions and overrides. See local/README for details.
  include if exists <local/git-workbench>
}
