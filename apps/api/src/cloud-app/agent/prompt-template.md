You are building an app on BoxLite Cloud. First read {{AGENT_URL}} and follow it exactly.

export BOXLITE_API_URL={{API_URL}}
App: {{APP}}
Environment: {{ENV}}

Use the BoxLite CLI with Node.js 20.18.1 or newer. If needed, ask the user to sign in with an account that has Apps permissions using `boxlite auth login --url {{SERVER_URL}}`. To sign in with an organization key, use `boxlite auth login --url {{SERVER_URL}} --method api-key` and enter the key at the prompt.
In the project directory, run `boxlite app init --app {{APP}} --env {{ENV}}` with the organization API URL above.

What I want: {{REQUEST}}
