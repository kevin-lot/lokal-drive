# Creating your Google OAuth client (once, free)

Lokal Drive connects to Google Drive with **your own** Google Cloud project. No billing
account is needed: the Drive API is free.

## 1. Project and API

1. Open <https://console.cloud.google.com/> **with the Google account whose Drive you want to
   sync**, and create a project (for example "Lokal Drive").
2. **APIs & Services → Library** → "Google Drive API" → **Enable**.

## 2. Consent screen (Google Auth Platform)

**Google Auth Platform → Get started**:

- App name: `Lokal Drive`; user support email: your address.
- **Audience: External.** "Internal" is only offered to Google Workspace organizations: a
  personal Gmail account cannot use it. Some consoles also offer **Personal**: if yours does,
  prefer it (no verification, no warning screen, no 7-day token expiry; only the project's
  owner can sign in, and the choice cannot be changed later).
- Contact information: your address.

## 3. Client

**Clients → Create client** → type **Desktop app** → Create. Keep the client ID and secret.

## 4. Publishing status: Testing or In production

An External app starts **in Testing**. That is enough for your own use:

1. **Audience → Test users → Add users**: add the Google account whose Drive you sync (an
   account you own). Only test users can sign in.
2. Everything works, with one catch: Google **revokes the login 7 days after each sign-in**,
   however much Lokal Drive is used meanwhile. Lokal Drive then shows a "Google login expired"
   notification: click *Sign in again* (or run `lokaldrive login`), approve in the browser,
   and syncing resumes by itself. Nothing is lost meanwhile: local files stay readable and
   changes wait to be sent.

To stop signing in every week, publish the app instead:

| Status | Login | Sign-in screen |
|---|---|---|
| **Testing** | expires 7 days after each sign-in | normal |
| **In production** (unverified): *Audience → Publish app* | never expires | Google warns that the app is unverified: click *Advanced* → *Go to Lokal Drive*. Limited to 100 users over the project's lifetime, plenty for personal use |

Verification is only needed to distribute the app to the public: for your own use, an
unverified app is fine. If the console asks for branding details before publishing (home page,
privacy policy), fill them in once the project has a public page; meanwhile Testing works.

### Why rclone did not ask every week

Unless you configured your own client, rclone signs in with **its own client**, which its
authors published and had verified by Google: its logins do not expire. With your own client in
Testing (as rclone's documentation also recommends, for speed), rclone has the same 7-day expiry
and needs `rclone config reconnect`. Lokal Drive has no shared client: each user brings their
own, so nobody's quota or access depends on a project they do not control.

## 5. Sign in

```bash
lokaldrive login
```

The command asks for the client ID, then the secret (hidden). The browser opens; once access is
granted, the client and the login are stored in the system keyring, and later logins ask for
nothing. `lokaldrive logout` revokes and forgets them. For scripts, `--client-id` (or
`LOKALDRIVE_CLIENT_ID`) and `LOKALDRIVE_CLIENT_SECRET` skip the prompts. The secret is never
given on the command line: other users of the computer could read it there.
