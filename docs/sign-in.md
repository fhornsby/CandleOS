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
install `kanidm-unixd`. Then add the computer on Ember Cloud's Computers
page, which gives it a join code such as `K7QF-3MXP-9D2H`, and either
choose **Join…** under Users in Candle Settings or run:

```sh
sudo candle-directory join
```

At a terminal it asks for the code in its three groups, putting the dashes
in itself; small letters are fine. Otherwise it reads the code from the
first line of standard input, which is how Candle Settings sends it, so
it's never on a command line. Ember Cloud swaps the code for the
computer's own key and says which sign-in server that's for. Then
`candle-directory` checks the server accepts the key, writes
`/etc/kanidm/config` and `/etc/kanidm/unixd`, puts Kanidm first for
`passwd` and `group` in `/etc/nsswitch.conf`, restarts `kanidm-unixd` and
checks it can reach the server. If any step fails, it puts every file
back. Kanidm's packages set up PAM themselves, so both logging in and
unlocking the screen go through it.

The computer has to know where Ember Cloud is: `--ember-cloud ADDRESS`,
or where the last join found it (`/etc/candle/ember-cloud`), or the
address a build was given (`CANDLE_EMBER_CLOUD` when `candle-directory`
is compiled). At a terminal it asks if none of those say. The Computers
page shows Ember Cloud's address under the code. Only `https://` is
accepted, except on the computer itself or its local network, for a test
copy of Ember Cloud.

Only members of the `candle_staff` group can log in, and members of
`candle_admins` are administrators: Ember Cloud says so along with the
key. Ember Cloud's staff page adds everyone it creates to `candle_staff`.
Each person gets a setup link from the staff page, which takes
them through choosing one password and, if the server insists, setting
up an authenticator app. Ember Cloud makes that password both their
Kanidm password and their **UNIX password**, which is the one computers
check. Someone who sets up on Kanidm's own page instead has to set the
UNIX password themselves there, and can make it different.

`candle-directory status` shows whether the computer has joined and
whether it can reach the server. `candle-directory leave` undoes the
join and wipes everything Kanidm remembered, so nobody from that server
can log in any more, even offline. Their home folders stay in `/home`.

`candle-directory` is written in Rust (`directory/`), with pure-Rust HTTPS
(rustls, with ring) that trusts the computer's own certificate
authorities.

## Join codes and keys

Kanidm normally lets anyone look its people up anonymously: their
usernames, names, groups (so who the administrators are) and when they
last changed their password. Computers use that to find people, but on a
server on the internet it tells anyone who to try. Ember Cloud's servers
turn anonymous lookups off, so each computer needs a key of its own: a
read-only Kanidm API token for the `candle_computers` service account,
which is in Kanidm's `idm_unix_authentication_read` group. This is how
Kanidm's own documentation sets up `kanidm-unixd` without anonymous
access.

That key is over a hundred characters, too long to type, so nobody sees
it. The join code stands in for it until the computer has it:

- Twelve characters from 31 that can't be taken for one another (no I, L
  or O, no 0 or 1), so about 2^59 codes. The dashes are only for reading.
- It works once, for 24 hours. Ember Cloud keeps only its SHA-256 hash.
- It's swapped at `POST /computer-api/join` on Ember Cloud, which anyone
  can call, so tries are limited to 60 every ten minutes from each
  network address (each /64 for IPv6). Nothing is said about a wrong
  code beyond that it didn't work.
- Ember Cloud makes the computer's key on the sign-in server only then,
  and doesn't keep it.

A code that ran out, or was lost, can be replaced with **New code** next
to the computer on the Computers page; the old one stops working. If a
join fails after the code was used, the computer is on Ember Cloud's
list but hasn't got its key: remove it there and add it again.

`candle-directory join` keeps the key in `/etc/kanidm/unixd-token`,
which only root can read, and hands it to `kanidm-unixd` as a systemd
credential, as Kanidm's service file suggests, since the service runs as
a user systemd makes up: see
`/etc/systemd/system/kanidm-unixd.service.d/candle-directory.conf`.
`candle-directory leave` deletes both.

Removing a computer on Ember Cloud's Computers page deletes its key, so
it can't look anyone up or hear about changes any more, and nobody new
can log in to it. People who have logged in to it before can still log
in to that computer with the password it remembers, as they can when
it's offline, and stopping their access on the staff page doesn't reach
it either. The key can't be used for anything else.

Sign-in servers that aren't on Ember Cloud, or that still allow
anonymous lookups (Ember Cloud servers made before computers needed
keys), are joined by address instead:
`sudo candle-directory join --server id.acme.example.com`, with
`--group` and `--admin-group` if theirs are called something else. It
asks for the computer's key the same way; leave it empty to look people
up anonymously. In Candle Settings, that's **Use an address instead**.

## Administrators

Members of the server's `candle_admins` group are administrators on the
computer. `candle-directory join` has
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

## Work accounts: calendars, contacts and mail

An organisation on Ember Cloud can also have a calendar service, which its
staff sign in to with the same accounts. Ember Cloud puts all of an
organisation's services under its address: if `/etc/candle/directory` says the
sign-in server is `id.acme.example.com`, the calendar server is
`mail.acme.example.com`, whenever one is set up, before or after the computer
joined. It's also where contacts are, and in time mail.

Each person signs in to it once, on each computer, in their browser, and
`candle-accounts` (`accounts/`) keeps the account for them. Candle's apps
(Candle Calendar now; contacts and mail apps later) ask it for a token
whenever they need one, so no app signs in for itself or keeps anything
secret.

`candle-accounts` signs in as the sign-in server's `candle-mail` app, through
the browser and back to `127.0.0.1` on a port of its own, with PKCE, asking
for `openid profile email` and `urn:ietf:params:oauth:scope:calendars` and
`contacts`. The calendar server only accepts tokens the sign-in server made
for that one app. Before the browser opens, it checks the calendar server is
there (`https://mail.acme.example.com/.well-known/caldav`), so nobody signs in
for nothing. A computer joined to a sign-in server that isn't on Ember Cloud
has no calendar server to find this way; one that hasn't joined can be given a
sign-in server by the app, and signs in there.

### How it keeps them safe

- **It's only on this computer.** It listens on `/run/candle-accounts/socket`,
  which systemd makes (`candle-accounts.socket`), and nothing else: the only
  network listener is the brief one on `127.0.0.1` while a browser sign-in
  comes back.
- **Only Candle's apps can ask.** The socket belongs to the `candle-accounts`
  group (0660), and Candle's apps are installed set-group-ID
  `candle-accounts`. A program someone runs can't connect, and the kernel
  won't let it look inside a set-group-ID app either (`/proc/PID/mem`,
  `environ`, `ptrace`), so it can't take the tokens from Candle's apps.
  `candle-accounts` checks who's asking with the kernel's word for it
  (`SO_PEERCRED`): the group, and whose account to answer for. Each person
  only ever gets their own account. Apps should still only send the tokens to
  the server `candle-accounts` names with them.
- **Apps don't keep the group.** As an app starts, it splits off a small
  helper that keeps it, whose only job is to connect to `candle-accounts`
  and pass the app the connection (the group that connected is what's
  checked). The app itself puts the group down for good, so everything it
  starts, such as the browser, is the person's own. It has to: libdbus
  won't use the session bus in a program that could take a group up again,
  and without it an app can't hear the desktop go light or dark, or use the
  desktop's file dialogues. Having started set-group-ID, the app is still
  one the person's other programs can't look inside. Its package sets it
  set-group-ID with `dpkg-statoverride`, so an administrator's own choice is
  kept; a set-group-ID app mustn't load libraries from beside itself
  (`$ORIGIN`), as the system won't. Candle Calendar is the first, and its
  `calendar.accounts` is the one to copy.
- **Refresh tokens are kept by the service, encrypted.** Each person's account
  is a file in its own folder (`/var/lib/private/candle-accounts/UID`), which
  only it can open, not in their home folder. Each is encrypted with
  XChaCha20-Poly1305, with the person's user ID bound in. The key is made the
  first time it starts (`candle-accounts-key.service`), sealed by
  `systemd-creds` in `/etc/credstore.encrypted/candle-accounts.key`: with the
  computer's TPM where it has one (with the `libtss2` libraries the package
  recommends), so a copy of the disk is no use elsewhere, otherwise with
  systemd's own secret, which only root can read. If the key can't be opened
  any more, a new one's made, and people sign in again.
- **Access tokens are short-lived and only in memory.** They last a quarter of
  an hour; refresh tokens change each time they're used. A refresh token
  lasts 30 days from when it was last used, which Ember Cloud sets on the
  `candle-mail` app (Kanidm's own 16 hours would mean signing in again each
  morning). The browser sign-in is needed once per person on each computer,
  and every Candle app shares it.
- **It has nothing else.** It runs as a user of its own that systemd makes
  each time (`DynamicUser=`), with no privileges, devices or home folders, and
  read-only everywhere but its folder. `systemd-analyze security` rates it
  1.2.
- **Signing out gives the token back.** The sign-in server's told
  (RFC 7009), so even the last access token stops working, and the file goes.

What it doesn't stop: a program running as someone could still run one of
Candle's apps with odd settings, or change the calendar copies in their home
folder, which the app would then send. Sandboxing apps would; that's for
later. For a lost computer, removing the person, or their sessions, on the
sign-in server stops their tokens working.

An app asks with a line of JSON and gets one back; see the comment at the top
of `accounts/src/main.rs`.

## Not yet

- Sign-ins that ask more than one question, such as a password and then a
  code. Kanidm only asks for the UNIX password, but Himmelblau (logging
  in with Microsoft Entra accounts) asks more, and the login screen
  answers only the first question (`shell/src/greetd.rs`).
