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
install `kanidm-unixd`. Then add the computer on Ember Cloud's computers
page, which gives it a join code, and either choose **Join…** under Users
in Candle Settings or run:

```sh
sudo candle-directory join id.acme.example.com
```

which asks for the join code without showing it (or reads it from the
first line of standard input, which is how Candle Settings sends it, so
it's never on a command line). It first checks the server accepts the
code. Then it writes `/etc/kanidm/config` and `/etc/kanidm/unixd`, puts Kanidm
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

## Join codes

Kanidm normally lets anyone look its people up anonymously: their
usernames, names, groups (so who the administrators are) and when they
last changed their password. Computers use that to find people, but on a
server on the internet it tells anyone who to try. Ember Cloud's servers
turn anonymous lookups off, so each computer needs a key of its own: the
join code, a read-only Kanidm API token for the `candle_computers`
service account, which is in Kanidm's `idm_unix_authentication_read`
group. This is how Kanidm's own documentation sets up `kanidm-unixd`
without anonymous access.

`candle-directory join` keeps the code in `/etc/kanidm/unixd-token`,
which only root can read, and hands it to `kanidm-unixd` as a systemd
credential, as Kanidm's service file suggests, since the service runs as
a user systemd makes up: see
`/etc/systemd/system/kanidm-unixd.service.d/candle-directory.conf`.
`candle-directory leave` deletes both.

Removing a computer on Ember Cloud's computers page deletes its key, so
it can't look anyone up or hear about changes any more, and nobody new
can log in to it. People who have logged in to it before can still log
in to that computer with the password it remembers, as they can when
it's offline, and stopping their access on the staff page doesn't reach
it either. The key can't be used for anything else.

Servers that still allow anonymous lookups (Ember Cloud servers made
before join codes, or other Kanidm servers) don't need a code: leave it
empty, and the computer looks people up anonymously as before.

## Administrators

Members of the server's `candle_admins` group (`--admin-group` chooses
another) are administrators on the computer. `candle-directory join` has
Kanidm add them to the computer's own `sudo` group, with
`[[kanidm.map_group]]` in `/etc/kanidm/unixd`. That's the group Debian's
`sudo` rules, polkit's "an administrator needs to allow this" prompts and
Candle Settings all go by, so nothing else needs changing. They answer
those prompts with their own password. They have to be able to log in as
well, so they must be in `candle_staff` too: Ember Cloud's staff page
sees to that when it makes someone an administrator.

The computer asks the server again whenever someone signs in or answers
a password prompt, and otherwise every five minutes. So taking someone's
administrator rights away reaches computers that are online within five
minutes. One that's offline keeps what it last knew until it's online.

The server has the group only if Ember Cloud set it up after
administrators were added, but joining is harmless without it: nobody
from the server is an administrator then.

## At the login screen

`candle-directory join` writes `/etc/candle/directory`. When that file
exists, the login screen adds **Other user**, where people type their
username, since they aren't in `/etc/passwd` to be listed. The login
screen also lists whoever logged in last, as Windows does.

Usernames are people's short names (`alice`, not
`alice@id.acme.example.com`). A home folder is named after the person's
Kanidm ID, which never changes, and `/home/alice` points to it.

## Not yet

- Sign-ins that ask more than one question, such as a password and then a
  code. Kanidm only asks for the UNIX password, but Himmelblau (logging
  in with Microsoft Entra accounts) asks more, and the login screen
  answers only the first question (`shell/src/greetd.rs`).
