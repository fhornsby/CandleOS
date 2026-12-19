# Signing in with an organisation's accounts

A Candle computer can let an organisation's staff log in with their own
accounts, kept on the organisation's [Kanidm](https://kanidm.com) server
(Ember Cloud sets one up from its CandleOS page). Kanidm's own client,
`kanidm-unixd`, does the work. It remembers people who have logged in, so
they can still log in while the computer is offline.

## Joining

The Candle ISO has `kanidm-unixd`, from Kanidm's own Debian packages
(`distro/live/config/archives/kanidm.list`). On another Debian system,
add those packages first (see <https://kanidm.github.io/kanidm_ppa/>) and
install `kanidm-unixd`. Then, with the address from the sign-in server's
page:

```sh
sudo candle-directory join id.acme.example.com
```

This writes `/etc/kanidm/config` and `/etc/kanidm/unixd`, puts Kanidm
first for `passwd` and `group` in `/etc/nsswitch.conf`, restarts
`kanidm-unixd` and checks it can reach the server. If any step fails, it
puts every file back. Kanidm's packages set up PAM themselves, so both
logging in and unlocking the screen go through it.

Only members of the `candle_staff` group can log in (`--group` chooses
another group). Ember Cloud's staff page adds everyone it creates to that
group. Each person gets a setup link from the staff page, which takes
them through choosing one password and, if the server insists, setting
up an authenticator app. Ember Cloud makes that password both their
Kanidm password and their **UNIX password**, which is the one computers
check. Someone who sets up on Kanidm's own page instead has to set the
UNIX password themselves there, and can make it different.

`candle-directory status` shows whether the computer has joined and
whether it can reach the server. `candle-directory leave` undoes the
join and wipes everything Kanidm remembered, so nobody from that server
can log in any more, even offline. Their home folders stay in `/home`.

## At the login screen

`candle-directory join` writes `/etc/candle/directory`. When that file
exists, the login screen adds **Other user**, where people type their
username, since they aren't in `/etc/passwd` to be listed. The login
screen also lists whoever logged in last, as Windows does.

Usernames are people's short names (`alice`, not
`alice@id.acme.example.com`). A home folder is named after the person's
Kanidm ID, which never changes, and `/home/alice` points to it.

## Not yet

- A button in Candle Settings, so joining doesn't need a terminal.
- Making people from the server administrators. Kanidm can add a group's
  members to a local group such as `sudo` (`[[kanidm.map_group]]` in
  `/etc/kanidm/unixd`), but `candle-directory` doesn't set this up yet.
- Sign-ins that ask more than one question, such as a password and then a
  code. Kanidm only asks for the UNIX password, but Himmelblau (logging
  in with Microsoft Entra accounts) asks more, and the login screen
  answers only the first question (`shell/src/greetd.rs`).
