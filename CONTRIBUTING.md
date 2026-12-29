# Contributing

Thank you for helping.

1. For anything larger than a small fix, open an issue first, so that nobody works for nothing.
2. Build it ([BUILDING.md](BUILDING.md)) and keep to the way the code around yours is written.
3. Add a test that fails without your change.
4. Run the tests of what you touched, and `cargo fmt` and `cargo clippy`.
5. Open a pull request that says what changes for the person using VoltGet.

## What we do not take

- Ways around DRM, logins, CAPTCHA or other access control.
- Lists of blocked or favoured websites.
- Telemetry, advertising, or a new network service.
- A new dependency without a reason that outweighs it. Its licence must fit AGPL-3.0-only.

## Licence of what you send

Your contribution is under VoltGet's licence, AGPL-3.0-only, and stays yours. Sign each commit off (`git commit -s`): that
is your word that you may give it, as the [Developer Certificate of Origin](https://developercertificate.org) says.

## Translations

The texts are in `apps/desktop/src/renderer/src/i18n/locales` (Windows and Linux) and `apps/android/app/src/main/res`
(Android). They were translated by machine: corrections by people who speak the language are very welcome.
