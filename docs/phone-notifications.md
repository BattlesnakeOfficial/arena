# Phone notifications

Arena sends some notifications to the Battlesnake iOS app through Apple's push service (APNs).
The code is in `server/src/apple_push.rs` (Apple's API), `server/src/models/phone.rs` (phones and
receipts) and `SendNotificationPhoneJob` in `server/src/jobs.rs`. It was added in DEV-3536.

Without a key everything still works: messages end as `transport_disabled` and nothing is sent.
Production and sandbox have separate keys, and each can be configured alone.

| Environment | Used by |
|---|---|
| `production` | TestFlight and App Store builds |
| `sandbox` | builds run from Xcode |

## 1. Create the production key

You need the Account Holder or Admin role in the Apple Developer account.

1. The app id `com.coreyja.battlesnake` needs the **Push Notifications** capability first. Turning
   it on makes the existing provisioning profiles `INVALID`: delete and recreate them before the
   next TestFlight build (DEV-3538).
2. Go to Certificates, Identifiers & Profiles → Keys → **+**.
3. Name it `Battlesnake push`, tick Apple Push Notifications service (APNs) and click Configure.
4. Choose the environment **Production** and the restriction **Topic Specific**, with the topic
   `com.coreyja.battlesnake`.
5. Register it and download the `.p8` file. Apple offers the download only once. Note the key id.

## 2. Create the sandbox key

Repeat step 1 with the name `Battlesnake push sandbox` and the environment **Sandbox**.

## 3. Store the keys

| Secret | Value |
|---|---|
| `arena/apple/push-key` | the whole production `.p8` file |
| `arena/apple/push-key-id` | the production key's id |
| `arena/apple/push-team-id` | `2U6LPQ7AH5`, used for both keys |
| `arena/apple/push-sandbox-key` | the whole sandbox `.p8` file |
| `arena/apple/push-sandbox-key-id` | the sandbox key's id |

Store each one with `setec put <name>`. Check the name first: `put` on an existing name adds a
version. The first version of a secret is active at once, and a later version has to be activated.

Byte's VM may not read `arena/*`, so the boot log in step 4 is the only proof that the names and
values are right. Never write a key or a key id into this repository.

## 4. Restart Arena

Keys are read once at boot. Re-run the "Deploy to Cloud Run" job of the **latest** successful run
on `main`. An older run would deploy older code.

Then check:

- The boot log line `Arena secrets loaded from setec` shows the push secrets as `present`.
- The boot log says `Apple push key loaded, phone messages on` for each environment.
- `/health` shows the `git_sha` of the latest `main`.

## 5. Send a test

Sign in to the app on a phone, allow notifications, then open `/admin/emails` and click **Send test
to my phones**. The page shows Apple's answer for each phone. A test records nothing, but a phone
that Apple calls gone (410) is removed, like for a real message.

Only the device that signed in last gets messages: signing in on a second device signs the first
one out.

| Apple's answer | Meaning |
|---|---|
| `200` | Accepted |
| `InvalidProviderToken` | The key, the key id or the team id is wrong, or they don't belong together |
| `BadEnvironmentKeyIdInToken` | The key is for the other environment: the two keys are swapped |
| `TopicDisallowed` | The key is for another topic, or the app id lacks the Push Notifications capability |
| `DeviceTokenNotForTopic` | The phone's token belongs to another app id than `com.coreyja.battlesnake` |
| `BadDeviceToken` | The phone registered with the wrong environment. The phone stays and is fixed when the app registers again |
| `Unregistered`, `ExpiredToken` (410) | The app was deleted or notifications were turned off. The phone is removed |

If the page shows no phone, check that the app's requests aren't refused. `/api/phones` and
`/api/notifications/*` answer `403` when `BATTLESNAKE_APP_CLIENT_ID` is missing or names another
OAuth client. The deploy sets it, so a new client needs a change in `.github/workflows/ci.yml`.

## 6. Change a key

Create the new key first, `put` and activate both the key and its id, restart (step 4), send a test
(step 5), and only then revoke the old key at Apple.

## What became of a message

`notification_pushes.outcome` is the result for the whole message:
`sent` (at least one phone accepted), `failed`, `expired` (older than six hours), `superseded` (a
newer message about the same snake arrived first), `opted_out`, `transport_disabled` (no key) or
`no_phone`. It is `NULL` while the job is still trying.

`notification_push_deliveries` has one row per phone, with Apple's `status` and `reason`. Its
outcomes are `accepted`, `dead_token`, `rejected`, `failed`, `expired`, `superseded`, `opted_out`,
`transport_disabled` and `no_phone`.

If a worker dies on its last attempt, cja can move the job to `dead_letter_jobs` without
running it again. Once no other copy of the job remains, the database marks pending
deliveries `failed` and keeps the recorded answers. One recorded acceptance still makes
the overall outcome `sent`.

```sql
SELECT p.outcome, COUNT(*)
FROM notification_pushes p
JOIN notifications n USING (notification_id)
WHERE n.created_at > now() - interval '7 days'
GROUP BY 1 ORDER BY 2 DESC;

SELECT d.environment, d.outcome, d.status, d.reason, COUNT(*)
FROM notification_push_deliveries d
JOIN notifications n USING (notification_id)
WHERE n.created_at > now() - interval '7 days'
GROUP BY 1, 2, 3, 4 ORDER BY 5 DESC;
```
