# Proposed Privacy Policy changes for Console analytics

## TL;DR

This proposed amendment to the [December 18, 2026 Privacy Policy](https://boxlite.ai/legal/privacy) explains four default-on Console settings and the account details we share. It has no effective date.

## Section 1. Information we collect

Replace the product analytics and combined recording and error rows with these five rows.

| What | Examples | Source |
| --- | --- | --- |
| Account details in analytics | Your name, email, email verification status, sign-in method, signup date, number of organizations, whether you own one, the use case chosen for your organization, and its plan and plan status | Your BoxLite account |
| Usage analytics | Console pages and features you use, API operations with their result, duration and type of client, when your organization's balance runs out or is restored, browser and device type, and visits to boxlite.ai linked to your account | Our servers, PostHog and Google Analytics |
| Session recordings | A masked replay of Console navigation, clicks and scrolling, including selected Box settings | PostHog |
| Error reports | Browser error type, the affected Console page and identifiers for your account and session | PostHog |
| Signup attribution | The referring site, referral code or campaign that brought you to BoxLite and when you arrived. If you came from boxlite.ai with marketing cookies on, its HubSpot visitor ID and your account email | Your browser, the Console and HubSpot |

## Section 4. Who we share it with

Replace the PostHog row and the HubSpot row.

| Provider | Purpose | Location |
| --- | --- | --- |
| PostHog | Website statistics. Console usage analytics with account details, masked session recordings, browser error reports and signup attribution are on by default. Section 9 explains your choices. | USA |
| HubSpot | Customer records. With signup attribution on, a new account's email and boxlite.ai HubSpot visitor ID, so earlier website visits join the contact. | USA |

## Section 9. Cookies

Replace the Console text between the sentences about Vercel Web Analytics and the blog. Keep the website and blog provisions unchanged.

**Your Console choices**

The Console at app.boxlite.ai uses necessary cookies to keep you signed in and secure your session.
**Usage analytics, Session recordings, Error reports and Signup attribution are on by default** for new and existing accounts. We honor saved opt-outs.

Where the law requires consent, we must obtain it before collection.

In the Console, choose **Profile → [Privacy](https://app.boxlite.ai/dashboard/user/privacy)** to change your choices without losing access.
You can turn off recordings, error reports and signup attribution separately. For example, turning off recordings leaves your error reporting and signup choices unchanged.

Turning off **Usage analytics** stops all four, including server-side usage events and account details.
Turning it back on restores your other saved choices. Each choice applies to your account and to organizations you created.

In an organization, a feature stays off if either you or the organization creator has turned it off.
We check both choices before sending recordings, errors or signup attribution.
Server-side usage events can take up to 30 seconds to stop, and transfers already in progress may finish.

**If you previously turned off recording alone**, the Console may have deleted that choice.
Without a saved opt-out, recording can start again. You can turn it off under **Privacy**.

**What these settings cover**

- **Usage analytics** — We use PostHog and Google Analytics based on our legitimate interest in improving the Console. PostHog stores a browser identifier. If you arrive with a website identifier, PostHog can link past visits to your account ID and email.
- **Account details** — Our servers send PostHog the details listed in section 1, about once a day while you are active. They also send a chosen use case when you save it, but no payment details. They follow the **Usage analytics** setting.
- **Balance changes** — Our servers tell PostHog when an organization's balance runs out and when it is restored, without the amount. They follow the **Usage analytics** setting.
- **Session recordings** — We use replay to find where people encounter problems. Recordings can show page layout, selected labels and values for CPU, memory, disk and duration. We mask free text, customer fields and secrets by default and exclude terminal content.
- **Error reports** — We use these reports to diagnose browser failures. We send the error type and a page template in place of the full URL. We omit error messages and stack traces.
- **Signup attribution** — We use the first eligible referral or campaign to understand how people find BoxLite. Before sign-in, the Console can store the source, campaign details and arrival time in your tab for up to 24 hours. After sign-in, BoxLite checks the arrival time and rejects entries that are 24 hours old or older.

We can send PostHog one signup report with the source, campaign details and identifiers for your new account and organization.
The report omits your arrival time. The 24-hour limit does not govern how long PostHog keeps the report.

You may arrive from a boxlite.ai link with marketing cookies on. Then, within 24 hours of signup, we send HubSpot your account email and the website's HubSpot visitor ID once. HubSpot links your earlier boxlite.ai visits to your contact.

Turning off signup attribution before submission prevents that report and the HubSpot link.
Usage analytics may still include campaign information and links to prior website visits.

Google tags in the Console follow regional consent settings.
In the EEA, UK, Switzerland, Brazil and Crown Dependencies, Google analytics and advertising storage start disabled.
Global Privacy Control disables that storage everywhere, independently of your PostHog settings.
