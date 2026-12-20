/*
    Signing in to an organisation's sign-in server as a desktop app does, by OpenID Connect: the
    authorisation code flow with PKCE, through the person's browser and back to this program,
    which listens on 127.0.0.1 on a port of its own (RFC 8252, OAuth 2.0 for Native Apps).

    Ember Cloud's sign-in servers are Kanidm. An app added there to run "on your staff's computers"
    is a public client that Kanidm lets come back to 127.0.0.1 on any port, so nothing about the
    computer has to be set up first: the app needs only the server's address and its client ID.

    Nothing here is kept: no tokens are written down, and the program forgets them when it closes.
    Only the standard library: std.net.curl (libcurl) for HTTPS, std.socket for the listener.
*/
module signin;

import core.time : Duration, MonoTime, minutes, msecs, seconds;
import std.algorithm : all, canFind, map, startsWith;
import std.array : appender, array, join, split;
import std.ascii : isAlphaNum;
import std.base64 : Base64URLNoPadding;
import std.conv : text, to;
import std.datetime.systime : Clock;
import std.digest.sha : sha256Of;
import std.json : JSONException, JSONType, JSONValue, parseJSON;
import std.net.curl : CurlException, HTTP;
import std.socket;
import std.string : indexOf, representation, strip, toLower;
import std.uri : decodeComponent, encodeComponent;

/// What Ember Cloud lets every app ask for.
enum scopes = "openid profile email groups";

/// The client ID Ember Cloud suggests for an app called Sign-in Check.
enum suggestedClientId = "sign-in-check";

/// Something went wrong, in words for the person using the program.
class SignInException : Exception
{
    this(string message, string file = __FILE__, size_t line = __LINE__) pure nothrow @safe
    {
        super(message, file, line);
    }
}

/// They stopped it, or it waited too long for the browser.
class Cancelled : SignInException
{
    this(string message = "Cancelled.") pure nothrow @safe
    {
        super(message);
    }
}

/// Where an app signs in, from the server's discovery document.
struct Server
{
    string host; /// "id.acme.example.com"
    string clientId;
    string issuer;
    string authorize;
    string token;
    string userInfo;
}

/// Who signed in, as the server told the app.
struct Person
{
    string username; /// preferred_username: what they log in to their computer with
    string name;
    string email;
    string subject; /// sub: what never changes about them, even if their username does
    string[] groups;
}

/// A sign-in that worked: who it was, and each thing that was checked on the way.
struct Result
{
    Person person;
    Server server;
    string[] checks;
}

/// The server's host from what someone typed: "id.acme.example.com", "https://id.acme.example.com/"
/// or an app's discovery address all give "id.acme.example.com". Null if it can't be one.
string hostOf(string typed)
{
    auto s = typed.strip;
    foreach (scheme; ["https://", "http://"])
        if (s.toLower.startsWith(scheme))
            s = s[scheme.length .. $];
    const slash = s.indexOf('/');
    if (slash >= 0)
        s = s[0 .. slash];
    s = s.toLower;
    // A name and, for testing, a port: nothing that could make the address mean something else
    if (s.length == 0 || s.length > 253 || !s.representation.all!(c => isAlphaNum(c) || c == '.' || c == '-' || c == ':'))
        return null;
    return s;
}

/// Whether a client ID is one Ember Cloud could have made: small letters, digits, - and _.
bool validClientId(string id)
{
    return id.length > 0 && id.length <= 64
        && id.representation.all!(c => (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '-' || c == '_');
}

/**
    Signs in, from start to finish.

    `progress` is told what's happening, in words. `openBrowser` is given the address the person
    signs in at. `cancelled` is asked, while waiting for the browser, whether to stop.
    Throws SignInException, with what went wrong, or Cancelled.
*/
Result signIn(string host, string clientId, scope void delegate(string) progress,
              scope void delegate(string url) openBrowser, scope bool delegate() cancelled,
              Duration patience = 10.minutes)
{
    if (host is null || host.length == 0)
        throw new SignInException("Type your organisation's sign-in server, such as id.acme.example.com.");
    if (!validClientId(clientId))
        throw new SignInException("Type the app's client ID, as Ember Cloud shows it: small letters, numbers, - and _.");

    Result result;
    progress("Finding the sign-in server…");
    auto server = discover(host, clientId);
    result.server = server;
    result.checks ~= "The sign-in server knows this app (" ~ clientId ~ ")";

    auto listener = new Listener;
    scope (exit) listener.close();
    const verifier = randomText(32);
    const state = randomText(16);
    const nonce = randomText(16);
    const url = server.authorize ~ "?" ~ form([
        "response_type": "code",
        "client_id": clientId,
        "redirect_uri": listener.returnAddress,
        "scope": scopes,
        "state": state,
        "nonce": nonce,
        "code_challenge": challengeOf(verifier),
        "code_challenge_method": "S256",
    ]);

    progress("Sign in in your browser. This app is waiting for it to send you back.");
    openBrowser(url);
    auto back = listener.wait(cancelled, patience);
    if (back.get("state", null) != state)
        throw new SignInException("The browser came back from a different sign-in. Please try again.");
    if (auto error = "error" in back)
        throw new SignInException(serverRefusal(*error, back.get("error_description", null)));
    const code = back.get("code", null);
    if (code.length == 0)
        throw new SignInException("The browser came back without a sign-in.");
    result.checks ~= "The browser sent you back to this app, from the sign-in it started";

    progress("Finishing signing in…");
    auto tokens = postForm(server.token, [
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": listener.returnAddress,
        "code_verifier": verifier,
        "client_id": clientId,
    ]);
    if (tokens.status != 200)
    {
        auto refusal = tryParse(tokens.body);
        throw new SignInException(serverRefusal(refusal.stringAt("error", text("HTTP ", tokens.status)),
                                                refusal.stringAt("error_description")));
    }
    auto answer = tryParse(tokens.body);
    const accessToken = answer.stringAt("access_token");
    const idToken = answer.stringAt("id_token");
    if (accessToken.length == 0 || idToken.length == 0)
        throw new SignInException("The sign-in server didn't give this app its tokens.");
    result.checks ~= "The sign-in server gave this app its tokens, for the PKCE code only it knew";

    auto claims = claimsOf(idToken);
    checkIdToken(claims, server, nonce);
    result.checks ~= "The ID token is from this server, for this app and this sign-in, and hasn't expired";

    progress("Reading who you are…");
    auto info = send("GET", server.userInfo, null, accessToken);
    if (info.status != 200)
        throw new SignInException(text("The sign-in server wouldn't say who signed in (HTTP ", info.status, ")."));
    auto user = tryParse(info.body);
    if (user.stringAt("sub") != claims.stringAt("sub"))
        throw new SignInException("The user info is for someone other than the ID token says.");
    result.checks ~= "The user info, read with the access token, is the same person";

    result.person = Person(
        user.stringAt("preferred_username", claims.stringAt("preferred_username")),
        user.stringAt("name", claims.stringAt("name")),
        user.stringAt("email", claims.stringAt("email")),
        user.stringAt("sub"),
        user.stringsAt("groups"));
    return result;
}

/// Group names for people: Kanidm gives each group twice, as its ID and as name@domain.
string[] groupNames(const string[] groups)
{
    import std.algorithm : filter, sort, uniq;
    import std.regex : ctRegex, matchFirst;

    enum uuid = ctRegex!`^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`;
    return groups.filter!(g => g.length && !matchFirst(g, uuid))
        .map!(g => g.indexOf('@') > 0 ? g[0 .. g.indexOf('@')] : g)
        .array.sort.uniq.array;
}

// ---- The server ----

/// The app's discovery document, which says where everything else is.
Server discover(string host, string clientId)
{
    auto address = "https://" ~ host ~ "/oauth2/openid/" ~ encodeComponent(clientId) ~ "/.well-known/openid-configuration";
    auto r = send("GET", address);
    if (r.status == 404 || r.status == 403 || r.status == 401)
        throw new SignInException("The sign-in server doesn't know an app called “" ~ clientId
            ~ "”. Check the client ID, and that the app has been added in Ember Cloud.");
    if (r.status != 200)
        throw new SignInException(text("The sign-in server answered HTTP ", r.status, " when asked about the app."));
    auto d = tryParse(r.body);
    auto server = Server(host, clientId, d.stringAt("issuer"), d.stringAt("authorization_endpoint"), d.stringAt("token_endpoint"),
                         d.stringAt("userinfo_endpoint"));
    foreach (endpoint; [server.authorize, server.token, server.userInfo])
        if (!endpoint.startsWith("https://"))
            throw new SignInException("The sign-in server's answer about the app isn't one this app understands.");
    if (!server.issuer.startsWith("https://" ~ host ~ "/"))
        throw new SignInException("The sign-in server says it's " ~ server.issuer ~ ", not " ~ host ~ ".");
    return server;
}

/// What the server's error codes mean, for people.
string serverRefusal(string error, string description)
{
    string said;
    switch (error)
    {
        case "access_denied": said = "The sign-in was refused, or you said no to it."; break;
        case "invalid_request":
        case "invalid_grant": said = "The sign-in server refused the sign-in."; break;
        case "unauthorized_client":
        case "invalid_client": said = "The sign-in server won't sign in to this app from this computer. In Ember Cloud, the app has to be one that runs on your staff's computers."; break;
        case "invalid_scope": said = "The sign-in server won't give this app what it asked for."; break;
        default: said = "The sign-in server refused the sign-in (" ~ error ~ ")."; break;
    }
    return description.length ? said ~ " It said: " ~ description : said;
}

/// Checks the ID token is the one this sign-in should have: who it's from, who it's for, for
/// which sign-in, and still current. It came straight from the server over HTTPS, so its
/// signature isn't what vouches for it here.
void checkIdToken(JSONValue claims, ref const Server server, string nonce)
{
    if (claims.stringAt("iss") != server.issuer)
        throw new SignInException("The ID token is from " ~ claims.stringAt("iss") ~ ", not this sign-in server.");
    const audience = claims.stringsAt("aud");
    if (!audience.canFind(server.clientId) && claims.stringAt("aud") != server.clientId)
        throw new SignInException("The ID token is for another app.");
    if (claims.stringAt("nonce") != nonce)
        throw new SignInException("The ID token is from another sign-in.");
    if (claims.numberAt("exp") <= Clock.currTime.toUnixTime)
        throw new SignInException("The ID token has expired already: is this computer's clock right?");
}

/// What's in a JWT, unchecked.
JSONValue claimsOf(string jwt)
{
    auto parts = jwt.split('.');
    if (parts.length != 3)
        throw new SignInException("The ID token isn't one this app can read.");
    try
    {
        auto payload = parts[1];
        while (payload.length && payload[$ - 1] == '=')
            payload = payload[0 .. $ - 1];
        return tryParse(cast(string) Base64URLNoPadding.decode(payload));
    }
    catch (Exception)
        throw new SignInException("The ID token isn't one this app can read.");
}

// ---- PKCE and randomness ----

/// `bytes` from the kernel's random numbers, as base64url: unguessable, and safe in a URL.
string randomText(size_t bytes)
{
    import std.stdio : File;

    auto random = new ubyte[bytes];
    auto source = File("/dev/urandom", "rb");
    if (source.rawRead(random).length != bytes)
        throw new SignInException("This computer couldn't make a random number.");
    return Base64URLNoPadding.encode(random).idup;
}

/// The S256 challenge for a PKCE verifier (RFC 7636).
string challengeOf(string verifier)
{
    return Base64URLNoPadding.encode(sha256Of(verifier)).idup;
}

// ---- HTTPS ----

struct Response
{
    int status;
    string body;
}

enum maxAnswer = 1024 * 1024;

Response send(string method, string url, string formBody = null, string bearer = null)
{
    auto http = HTTP(url);
    http.connectTimeout = 15.seconds;
    http.operationTimeout = 60.seconds;
    http.addRequestHeader("Accept", "application/json");
    if (bearer.length)
        http.addRequestHeader("Authorization", "Bearer " ~ bearer);
    if (method == "POST")
    {
        http.method = HTTP.Method.post;
        http.setPostData(formBody, "application/x-www-form-urlencoded");
    }
    auto received = appender!(ubyte[]);
    bool tooBig;
    http.onReceive = (ubyte[] data) {
        if (received.data.length + data.length > maxAnswer)
        {
            tooBig = true;
            return 0; // stops the transfer
        }
        received.put(data);
        return data.length;
    };
    try
        http.perform();
    catch (CurlException e)
    {
        if (tooBig)
            throw new SignInException("The sign-in server's answer was far too long.");
        throw new SignInException("Couldn't reach " ~ hostOfUrl(url) ~ ": " ~ plainCurl(e.msg));
    }
    return Response(http.statusLine.code, cast(string) received.data.idup);
}

Response postForm(string url, string[string] fields)
{
    return send("POST", url, form(fields));
}

/// libcurl's message, without where in Phobos it came from.
string plainCurl(string message)
{
    const at = message.indexOf(" on handle ");
    return at > 0 ? message[0 .. at] : message;
}

string hostOfUrl(string url)
{
    auto h = hostOf(url);
    return h is null ? url : h;
}

/// application/x-www-form-urlencoded, as both query strings and token requests are.
string form(string[string] fields)
{
    import std.algorithm : sort;

    return fields.keys.sort.map!(k => encodeComponent(k) ~ "=" ~ encodeComponent(fields[k])).join("&");
}

/// The query of a URL path such as "/?code=x&state=y".
string[string] queryOf(string target)
{
    string[string] fields;
    const q = target.indexOf('?');
    if (q < 0)
        return fields;
    auto query = target[q + 1 .. $];
    const hash = query.indexOf('#');
    if (hash >= 0)
        query = query[0 .. hash];
    foreach (pair; query.split('&'))
    {
        if (pair.length == 0)
            continue;
        const eq = pair.indexOf('=');
        auto key = eq < 0 ? pair : pair[0 .. eq];
        auto value = eq < 0 ? "" : pair[eq + 1 .. $];
        try
            fields[decode(key)] = decode(value);
        catch (Exception)
            continue; // not something the server sent
    }
    return fields;
}

private string decode(string s)
{
    import std.array : replace;

    return decodeComponent(s.replace("+", " "));
}

// ---- JSON ----

JSONValue tryParse(string s)
{
    try
    {
        auto j = parseJSON(s);
        if (j.type == JSONType.object)
            return j;
    }
    catch (JSONException)
    {
    }
    throw new SignInException("The sign-in server's answer isn't one this app can read.");
}

/// A string from an object, or `otherwise`.
string stringAt(JSONValue j, string key, string otherwise = "")
{
    if (j.type != JSONType.object)
        return otherwise;
    if (auto v = key in j.object)
        if (v.type == JSONType.string)
            return v.str;
    return otherwise;
}

/// A list of strings from an object: empty if it isn't one.
string[] stringsAt(JSONValue j, string key)
{
    if (j.type != JSONType.object)
        return null;
    if (auto v = key in j.object)
        if (v.type == JSONType.array)
            return v.array.map!(e => e.type == JSONType.string ? e.str : null).array;
    return null;
}

long numberAt(JSONValue j, string key)
{
    if (j.type == JSONType.object)
        if (auto v = key in j.object)
        {
            if (v.type == JSONType.integer)
                return v.integer;
            if (v.type == JSONType.uinteger)
                return cast(long) v.uinteger;
            if (v.type == JSONType.float_)
                return cast(long) v.floating;
        }
    return 0;
}

// ---- Where the browser comes back to ----

/// Listens on 127.0.0.1, on a port the kernel picks, for the browser to come back.
final class Listener
{
    private Socket socket;
    private ushort port;

    this()
    {
        socket = new TcpSocket(AddressFamily.INET);
        socket.bind(new InternetAddress("127.0.0.1", InternetAddress.PORT_ANY));
        socket.listen(8);
        port = (cast(InternetAddress) socket.localAddress).port;
    }

    /// Where the browser is sent back to.
    string returnAddress() const
    {
        return text("http://127.0.0.1:", port, "/");
    }

    void close()
    {
        socket.close();
    }

    /// The fields the browser came back with. Throws Cancelled if `cancelled` says so or
    /// `patience` runs out first.
    string[string] wait(scope bool delegate() cancelled, Duration patience)
    {
        const until = MonoTime.currTime + patience;
        auto ready = new SocketSet;
        while (true)
        {
            if (cancelled())
                throw new Cancelled;
            if (MonoTime.currTime > until)
                throw new Cancelled("Nobody signed in in the browser, so this app stopped waiting.");
            ready.reset();
            ready.add(socket);
            if (Socket.select(ready, null, null, 250.msecs) <= 0)
                continue;
            Socket client;
            try
                client = socket.accept();
            catch (SocketException)
                continue;
            scope (exit)
                client.close();
            auto target = readRequest(client);
            if (target is null)
                continue; // a browser opening a connection it never used
            auto path = target;
            const q = path.indexOf('?');
            if (q >= 0)
                path = path[0 .. q];
            if (path != "/")
            {
                reply(client, "404 Not Found", "Not here.");
                continue; // a favicon, say
            }
            auto fields = queryOf(target);
            if ("code" !in fields && "error" !in fields)
            {
                reply(client, "400 Bad Request", "This address is only for a sign-in coming back.");
                continue;
            }
            reply(client, "200 OK", "error" in fields
                ? "The sign-in didn't finish. Go back to Sign-in Check to see why."
                : "You're signed in. You can close this tab and go back to Sign-in Check.");
            return fields;
        }
    }

    /// The target of a GET, "/?code=...", or null.
    private static string readRequest(Socket client)
    {
        client.setOption(SocketOptionLevel.SOCKET, SocketOption.RCVTIMEO, 5.seconds);
        auto request = appender!(char[]);
        char[4096] buffer;
        while (request.data.length < 32 * 1024 && request.data.indexOf("\r\n\r\n") < 0)
        {
            const got = client.receive(buffer[]);
            if (got <= 0)
                break;
            request.put(buffer[0 .. got]);
        }
        const line = request.data.indexOf("\r\n");
        if (line <= 0)
            return null;
        auto words = request.data[0 .. line].idup.split(' ');
        if (words.length != 3 || words[0] != "GET")
            return null;
        return words[1];
    }

    private static void reply(Socket client, string status, string message)
    {
        const page = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Sign-in Check</title>"
            ~ "<style>body{font:16px system-ui,sans-serif;margin:4em auto;max-width:32em;padding:0 1em}</style></head>"
            ~ "<body><h1>Sign-in Check</h1><p>" ~ message ~ "</p></body></html>";
        const head = text("HTTP/1.1 ", status, "\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: ", page.length,
                          "\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n");
        client.send(head ~ page);
    }
}

unittest
{
    assert(hostOf("id.acme.example.com") == "id.acme.example.com");
    assert(hostOf("  https://ID.Acme.example.com/ ") == "id.acme.example.com");
    assert(hostOf("https://id.acme.example.com/oauth2/openid/x/.well-known/openid-configuration") == "id.acme.example.com");
    assert(hostOf("localhost:8443") == "localhost:8443");
    assert(hostOf("") is null);
    assert(hostOf("evil.com@id.acme.example.com") is null);
    assert(validClientId("sign-in-check") && !validClientId("Sign In") && !validClientId(""));
    // RFC 7636's own example
    assert(challengeOf("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk") == "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    auto q = queryOf("/?code=a%2Bb&state=x+y&empty=&error_description=Nope%21");
    assert(q["code"] == "a+b" && q["state"] == "x y" && q["empty"] == "" && q["error_description"] == "Nope!");
    assert(form(["b": "2 3", "a": "1&"]) == "a=1%26&b=2%203");
    assert(randomText(32).length == 43);
    assert(groupNames(["00000000-0000-0000-0000-000000000035", "idm_all_persons@idm.acme.test", "candle_staff@idm.acme.test"])
           == ["candle_staff", "idm_all_persons"]);
}
