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

An External app starts **in Testing**. Lokal Drive works, with one catch:

| Status | What happens |
|---|---|
| **Testing** | Add your address under *Audience → Test users*. Google **revokes the login after 7 days**: Lokal Drive then shows a "Google login expired" notification, and `lokaldrive login` reconnects (everything else is kept). |
| **In production** (unverified) | *Audience → Publish app*. The login no longer expires. At sign-in, Google warns that the app is unverified: click *Advanced* → *Go to Lokal Drive*. Limited to 100 users over the project's lifetime, which is plenty for personal use. |

Verification is only needed to distribute the app to the public: for your own use, an
unverified app is fine. If the console asks for branding details before publishing (home page,
privacy policy), fill them in once the project has a public page; meanwhile Testing works.

## 5. Sign in

```bash
lokaldrive login
```

The command asks for the client ID, then the secret (hidden). The browser opens; once access is
granted, the client and the login are stored in the system keyring, and later logins ask for
nothing. `lokaldrive logout` revokes and forgets them. For scripts, `--client-id` and
`--client-secret` (or `LOKALDRIVE_CLIENT_ID` and `LOKALDRIVE_CLIENT_SECRET`) skip the prompts.
