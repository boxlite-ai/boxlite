/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Highlight, Prism, themes } from 'prism-react-renderer'
import { useTheme } from '@/contexts/ThemeContext'
import { readableCodeTheme } from '@/lib/readable-code-theme'

// The surfaces the code is drawn on: `--code-background` in each theme, and the darker of the
// Quickstart surfaces. A token colour that passes on these passes on all of them.
const oneDark = readableCodeTheme(themes.oneDark, '#121212')
const oneLight = readableCodeTheme(themes.oneLight, '#f5f7fa')

const languageAliases: Record<string, string> = {
  sh: 'bash',
  shell: 'bash',
}

function registerBashGrammar() {
  const languages = Prism.languages as typeof Prism.languages & {
    bash?: unknown
    sh?: unknown
    shell?: unknown
  }
  if (languages.bash) {
    return
  }

  languages.bash = {
    shebang: {
      pattern: /^#!\s*\/.*/,
      alias: 'important',
    },
    comment: {
      pattern: /(^|[^"{\\$])#.*/,
      lookbehind: true,
    },
    string: [
      {
        pattern: /"(?:\\[\s\S]|\$\([^)]+\)|\$(?!\()|`[^`]+`|[^"\\`$])*"/,
        greedy: true,
        inside: {
          variable: /\$(?:\w+|[#?*!@$]|\{[^}]+\})/,
        },
      },
      {
        pattern: /'[^']*'/,
        greedy: true,
      },
    ],
    variable: /\$(?:\w+|[#?*!@$]|\{[^}]+\})/,
    function: {
      pattern: /(^|[\s;|&])(?:bash|boxlite|cc|command|curl|date|echo|jq|mv|printf|read|stty|tar)(?=$|[\s;|&])/,
      lookbehind: true,
    },
    keyword: {
      pattern: /(^|[\s;|&])(?:case|do|done|elif|else|esac|fi|for|function|if|in|select|then|until|while)(?=$|[\s;|&])/,
      lookbehind: true,
    },
    builtin: {
      pattern: /(^|[\s;|&])(?:export|set|test|trap|type)(?=$|[\s;|&])/,
      lookbehind: true,
      alias: 'class-name',
    },
    boolean: {
      pattern: /(^|[\s;|&])(?:false|true)(?=$|[\s;|&])/,
      lookbehind: true,
    },
    operator: /\d?<>|>\||\+=|=[=~]?|!=?|<<[<-]?|[&\d]?>>|\d[<>]&?|[<>][&=]?|&[>&]?|\|[&|]?/,
    punctuation: /\$?\(\(?|\)\)?|\.\.|[{}[\];\\]/,
  }
  languages.sh = languages.bash
  languages.shell = languages.bash
}

registerBashGrammar()

export default function HighlightedCode({ code, language }: { code: string; language: string }) {
  const { resolvedTheme } = useTheme()

  return (
    <Highlight
      theme={resolvedTheme === 'dark' ? oneDark : oneLight}
      code={code}
      language={languageAliases[language] ?? language}
    >
      {({ style, tokens, getLineProps, getTokenProps }) => (
        <span style={{ ...style, backgroundColor: 'transparent' }}>
          {tokens.map((line, i) => (
            <span key={i} {...getLineProps({ line, className: 'block' })}>
              {line.map((token, j) => (
                <span key={j} {...getTokenProps({ token })} />
              ))}
            </span>
          ))}
        </span>
      )}
    </Highlight>
  )
}
