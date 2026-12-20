/*
    Sign-in Check without a window, for tests and for checking from a terminal:

        candle-sign-in-check-cli id.acme.example.com sign-in-check

    It prints the address to sign in at, on a line of its own after "Sign in at: ", opens it in
    the browser unless --no-browser, waits for the browser to come back, and prints who signed in.
    Exits 0 if it worked.
*/
module cli;

import std.process : Config, spawnProcess;
import std.stdio : File, stderr, stdout, writeln;
import signin;

int main(string[] args)
{
    bool browser = true;
    string[] rest;
    foreach (a; args[1 .. $])
    {
        if (a == "--no-browser")
            browser = false;
        else
            rest ~= a;
    }
    if (rest.length != 2)
    {
        stderr.writeln("Usage: candle-sign-in-check-cli [--no-browser] SERVER CLIENT-ID");
        return 2;
    }
    try
    {
        auto result = signIn(hostOf(rest[0]), rest[1],
            (string what) { stderr.writeln(what); },
            (string url) {
                writeln("Sign in at: ", url);
                stdout.flush();
                if (browser)
                    spawnProcess(["xdg-open", url], File("/dev/null"), File("/dev/null", "w"), File("/dev/null", "w"), null,
                                 Config.detached);
            },
            () => false);
        writeln("Signed in as: ", result.person.name, " (", result.person.username, ")");
        writeln("Email: ", result.person.email.length ? result.person.email : "(none)");
        writeln("Groups: ", groupNames(result.person.groups));
        foreach (check; result.checks)
            writeln("✓ ", check);
        return 0;
    }
    catch (SignInException e)
    {
        stderr.writeln("Didn't sign in: ", e.msg);
        return 1;
    }
}
