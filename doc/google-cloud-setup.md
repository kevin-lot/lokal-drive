# Create your Google OAuth client

Lokal Drive connects to Google Drive through **your own** Google Cloud project. You do this
one time. It is free: the Drive API does not need a billing account.

## 1. Create the project and enable the API

1. Open <https://console.cloud.google.com/>. Use the Google account of the Drive that you
   want to use with Lokal Drive.
2. Create a project, for example "Lokal Drive".
3. Go to **APIs & Services → Library**.
4. Find "Google Drive API" and click **Enable**.

## 2. Set the consent screen

Go to **Google Auth Platform → Get started**, and set these values:

| Field | Value |
|---|---|
| App name | `Lokal Drive` |
| User support email | Your email address |
| Audience | **External** (see below) |
| Contact information | Your email address |

About the audience:

- **Internal** is only for Google Workspace organizations. A personal Gmail account cannot
  use it.
- Some consoles also show **Personal**. If you see it, select it. Then you do not need
  verification, Google shows no warning, and the login does not expire after 7 days. Only
  the owner of the project can sign in. You cannot change this choice later.

## 3. Create the client

1. Go to **Clients → Create client**.
2. For the type, select **Desktop app**, then click **Create**.
3. Keep the client ID and the client secret.

## 4. Select the publishing status

An External app starts in **Testing**. This status is sufficient for your own use:

1. Go to **Audience → Test users → Add users**.
2. Add the Google account of your Drive. Only test users can sign in.

In Testing, Google cancels the login **7 days after each sign-in**. Then Lokal Drive shows a
"Google login expired" notification. To continue:

1. Click *Sign in again*, or run `lokaldrive login`.
2. Accept in the browser.

The sync then starts again. You lose nothing: you can still read the local files, and the
changes wait until you sign in.

To sign in only one time, publish the app:

| Status | Login | Sign-in screen |
|---|---|---|
| **Testing** | Expires 7 days after each sign-in. | Normal. |
| **In production**, not verified (*Audience → Publish app*) | Does not expire. | Google tells you that the app is not verified. Click *Advanced → Go to Lokal Drive*. A maximum of 100 users can sign in during the life of the project. This is sufficient for personal use. |

You only need verification to give the app to the public. For your own use, an app that is
not verified is correct. Before you publish, the console can ask for branding details (a
home page, a privacy policy). Give them when the project has a public page. Until then, use
Testing.

### Why rclone did not ask every week

If you did not configure your own client, rclone uses **its own client**. The rclone
authors published this client, and Google verified it, so its logins do not expire. With
your own client in Testing, rclone also asks again after 7 days (`rclone config reconnect`).

Lokal Drive has no shared client. Each user uses their own client. Thus the quota and the
access of a user do not depend on a project of a different person.

## 5. Sign in

The easiest way: open **Lokal Drive** in the applications menu, and follow the steps of the
assistant.

On the command line:

```bash
lokaldrive login
```

1. The command asks for the client ID, then for the client secret. It does not show the
   secret.
2. The browser opens. Give access.

Lokal Drive keeps the client and the login in the keyring of the system. The next sign-ins
do not ask for them again. `lokaldrive logout` cancels the login, and removes it and the client.

For scripts, give the client ID with `--client-id` or `LOKALDRIVE_CLIENT_ID`, and the secret
with `LOKALDRIVE_CLIENT_SECRET`. Lokal Drive does not accept the secret on the command line,
because other users of the computer can read it there.
