# Sign-in Check

A small Candle app, in D with [Mayfair](https://github.com/fhornsby/MayfairUI),
that checks signing in to apps with your organisation's account works: it signs
you in the way an app on a Candle computer does, through the browser and back,
and shows what the app is told about you and what it checked on the way.

To try it:

1. In Ember Cloud, open your organisation's sign-in service, then **Apps**, and
   add an app called Sign-in Check that runs **on your staff's computers**. Its
   client ID is `sign-in-check`.
2. Open Sign-in Check on a Candle computer. On a computer that has joined the
   organisation the sign-in server is filled in already; otherwise type it, such
   as `id.acme.example.com`.
3. Press **Sign in**, sign in in the browser it opens, and come back.

## How it signs in

OpenID Connect's authorisation code flow with PKCE, as RFC 8252 (OAuth 2.0 for
Native Apps) describes: the app listens on `127.0.0.1` on a port the kernel
picks, opens the sign-in page with `xdg-open`, and the browser comes back to it
there with a code, which only this app can turn into tokens. Kanidm lets an
app that Ember Cloud added as one on staff's computers come back to the computer
itself on any port. Nothing is written down: the tokens are forgotten when it
closes.

`source/signin.d` is the signing in, with only D's standard library (libcurl for
HTTPS); `source/app.d` is the window. Copy `signin.d` into another Candle app to
sign in the same way.

## Building and testing

    dub build                  # the app
    dub build -c cli           # candle-sign-in-check-cli, the same without a window
    ldc2 -unittest -main -run source/signin.d

`candle-sign-in-check-cli [--no-browser] SERVER CLIENT-ID` prints the address
to sign in at, waits for the browser, and prints who signed in, so a test can
sign in with a scripted browser. The Candle ISO's workflow packages the app from
here with `distro/apps/candle-sign-in-check/debian`.
