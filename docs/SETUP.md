# Setting up gdrive

gdrive uses your own Google OAuth client, so no third party sits between you
and your files. You do this once.

1. Open <https://console.cloud.google.com/> and create a project.
2. **APIs & Services → Library**: enable **Google Drive API**.
3. **Google Auth Platform** (OAuth consent screen): choose **External**, fill in
   the app name and your e-mail, and add the scope
   `https://www.googleapis.com/auth/drive`.
4. **Publish the app** (status "In production"). Do not submit it for
   verification. If it stays in "Testing", Google signs you out every 7 days.
5. **Clients → Create client → Desktop app**, then **download the JSON**.
6. Give gdrive the file, in one of these ways:
   - In the app: **Continue with Google**, then **Choose file…** when asked (once).
   - On the command line: `gdrivectl login client_secret_….json`.
   - To ship it inside the package, so nobody is asked: save it as
     `data/client.json` and run `packaging/build-deb.sh`.
7. Your browser opens. Google warns that the app is unverified: it is your own
   app, so choose **Advanced → Go to … (unsafe)** and allow access.

The refresh token and client secret are stored in your desktop keyring.

## After signing in

- **Folders → Add folder…** and choose *Backup* (upload only) or *Two-way sync*.
- **Settings → Start at login** to keep syncing after a restart.

## Exclusions

Patterns use `.gitignore` syntax: `*.iso`, `build/`, `/only-at-top`, `!keep.log`.
You can set them for all folders, for one folder, or in a `.gdriveignore` file
inside a folder. `node_modules/`, virtualenvs and caches are excluded by default.
Adding an exclusion never deletes anything from Drive.

## Removing your data

`sudo apt remove com.segar.gdrivesync` leaves your files and settings. To erase the settings
and sync state as well, delete `~/.config/gdrive-sync` and
`~/.local/share/gdrive-sync`, and remove the "gdrive" entries in your keyring.
