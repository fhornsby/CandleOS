/*
    Sign-in Check: checks that signing in to apps with your organisation's account works, as a
    Candle app does it. Type the sign-in server (filled in already on a computer that has joined
    one) and the client ID of an app added in Ember Cloud to run on your staff's computers, press
    Sign in, sign in in the browser, and it shows who it was told signed in, and what it checked.

    The signing in itself is in signin.d, which knows nothing of the window.
*/
module app;

import core.atomic : atomicLoad, atomicStore;
import core.thread : Thread;
import std.file : readText;
import std.process : Config, environment, spawnProcess;
import std.stdio : File;
import std.string : join, strip;
import mayfair;
import signin;

/// Where candle-directory writes down the sign-in server the computer joined.
enum joinedServerFile = "/etc/candle/directory";

final class SignInCheck
{
    private TextField server;
    private TextField clientId;
    private Button signInButton;
    private Button cancelButton;
    private Label status;
    private Column result;
    private Label who;
    private Label details;
    private Label checks;
    private shared bool cancelled;
    private bool running;

    Widget build()
    {
        auto page = new Column;
        page.styleClass.add("page");
        page.setSpacing(10);

        page.add(new Label("Check signing in to apps").styleClass("heading"));
        page.add(new Label("Signs you in with your organisation’s account the way an app on this computer does: through "
                ~ "your browser, which then sends you back here. It shows what the app is told about you.").wrapText(true));

        page.add(new Label("Sign-in server").styleClass("field-label"));
        server = new TextField(joinedServer()).promptText("id.example.com");
        server.onAction(&start);
        page.add(server);

        page.add(new Label("Client ID").styleClass("field-label"));
        clientId = new TextField(suggestedClientId).promptText(suggestedClientId);
        clientId.onAction(&start);
        page.add(clientId);
        page.add(new Label("In Ember Cloud, add an app that runs on your staff’s computers. Use its client ID here.")
                .wrapText(true).styleClass("hint"));

        auto buttons = new Row;
        buttons.setSpacing(8);
        signInButton = new Button("Sign in");
        signInButton.setDefaultButton(true);
        signInButton.onAction(&start);
        cancelButton = new Button("Cancel");
        cancelButton.onAction({ atomicStore(cancelled, true); });
        cancelButton.setVisible(false);
        buttons.add(signInButton);
        buttons.add(cancelButton);
        page.add(buttons);

        status = new Label("").wrapText(true).selectable(true);
        status.setVisible(false);
        page.add(status);

        result = new Column;
        result.setSpacing(6);
        result.styleClass.add("result");
        who = new Label("").styleClass("who").wrapText(true);
        details = new Label("").wrapText(true).selectable(true);
        checks = new Label("").wrapText(true);
        result.add(who);
        result.add(details);
        result.add(new Label("What was checked").styleClass("field-label"));
        result.add(checks);
        result.setVisible(false);
        page.add(result);

        // Only up and down, so the text wraps to the window
        // In the centre of a Dock, which keeps it the window's width, so the text wraps to it
        auto window = new Dock;
        window.setCentre(new ScrollPane(page).fitToWidth(true));
        return window;
    }

    private void start()
    {
        if (running)
            return;
        const host = hostOf(server.text);
        const id = clientId.text.strip;
        result.setVisible(false);
        if (host is null)
            return say("Type your organisation’s sign-in server, such as id.acme.example.com.", true);
        if (!validClientId(id))
            return say("Type the app’s client ID, as Ember Cloud shows it: small letters, numbers, - and _.", true);

        busy(true);
        say("Starting…");
        atomicStore(cancelled, false);
        new Thread({
            try
            {
                auto r = signIn(host, id,
                    (string what) { Platform.runLater({ say(what); }); },
                    (string url) { openBrowser(url); },
                    () => atomicLoad(cancelled));
                Platform.runLater({ show(r); });
            }
            catch (Cancelled e)
            {
                const message = e.msg;
                Platform.runLater({ busy(false); say(message); });
            }
            catch (Exception e)
            {
                const message = e.msg;
                Platform.runLater({ busy(false); say(message, true); });
            }
        }).start();
    }

    /// The browser the desktop chose. If there isn't one, the address to copy into one.
    private void openBrowser(string url)
    {
        try
        {
            spawnProcess(["xdg-open", url], File("/dev/null"), File("/dev/null", "w"), File("/dev/null", "w"), null,
                         Config.detached);
        }
        catch (Exception)
        {
            Platform.runLater({ say("This computer has no browser to open. Open this address in one:\n" ~ url); });
        }
    }

    private void show(Result r)
    {
        busy(false);
        status.setVisible(false);
        const p = r.person;
        who.setText("Signed in as " ~ (p.name.length ? p.name : p.username));
        string[] lines;
        lines ~= "Username: " ~ p.username;
        lines ~= "Email: " ~ (p.email.length ? p.email : "none");
        const groups = groupNames(p.groups);
        lines ~= "Groups: " ~ (groups.length ? groups.join(", ") : "none");
        lines ~= "Sign-in server: " ~ r.server.host;
        const here = environment.get("USER", "");
        if (here.length)
            lines ~= "Logged in to this computer as: " ~ here
                ~ (here == p.username ? " (the same person)" : " (not the same username)");
        details.setText(lines.join("\n"));
        string[] ticks;
        foreach (c; r.checks)
            ticks ~= "✓ " ~ c;
        checks.setText(ticks.join("\n"));
        result.setVisible(true);
    }

    private void say(string what, bool problem = false)
    {
        status.setText(what);
        if (problem)
            status.styleClass.add("problem");
        else
            status.styleClass.remove("problem");
        status.setVisible(true);
    }

    private void busy(bool now)
    {
        running = now;
        signInButton.setDisable(now);
        server.setDisable(now);
        clientId.setDisable(now);
        cancelButton.setVisible(now);
    }
}

/// The server candle-directory joined this computer to, or "" if it hasn't joined one.
string joinedServer()
{
    try
        return readText(joinedServerFile).strip;
    catch (Exception)
        return "";
}

void main()
{
    auto app = new App("Sign-in Check");
    app.setId("dev.candle.SignInCheck");
    app.setSize(560, 620);
    auto check = new SignInCheck;
    auto scene = new Scene(check.build());
    scene.titleBar(new TitleBar("Sign-in Check"));
    scene.stylesheets.add(candleStylesheet);
    scene.stylesheets.add(stylesheet!(resource!"sign-in-check.css"));
    app.scene = scene;
    app.run();
}
