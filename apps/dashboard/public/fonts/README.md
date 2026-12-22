# Console fonts

Unmodified upstream variable WOFF2 files, self-hosted to keep typography independent
of third-party font requests. These fonts use SIL Open Font License 1.1; retain the adjacent
copyright and license files when redistributing.

| Asset                       | Source                                                                                                                                                                          | CSS weights | Bytes   |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------- | ------- |
| `Manrope.woff2` | [BoxLite homepage](https://boxlite.ai/_next/static/media/675812cc1bc8d273-s.p.woff2) | 300–800 | 24,532 |
| `Newsreader.woff2` | [BoxLite homepage](https://boxlite.ai/_next/static/media/257fdc6368e64b83-s.p.woff2) | 300–700 | 58,084 |
| `InterVariable-4.001.woff2` | [rsms/inter, 353b61b9](https://github.com/rsms/inter/blob/353b61b9f4430d5f420d56605a6e7993e0941470/docs/font-files/InterVariable.woff2)                                         | 100–900     | 352,240 |
| `CommitMono-1.143.woff2`    | [eigilnikolajsen/commit-mono, d407cd2b](https://github.com/eigilnikolajsen/commit-mono/blob/d407cd2bf8e01ca1db70544052fbbb9606406c3b/src/fonts/fontlab/CommitMonoV143-VF.woff2) | 200–700     | 86,768  |

All four faces use normal style. Commit Mono's source includes an italic axis, but this
console does not register a separate italic face or apply website customization.

SHA-256:

```text
8c2def024c1bf31aacf3624ae3c4d701269b4ec3dc765c04830839f0d36b2d9e  Manrope.woff2
62981321d9a3cc7a61a73792729043703fd6112da86e8ec848bb57f088578757  Newsreader.woff2
693b77d4f32ee9b8bfc995589b5fad5e99adf2832738661f5402f9978429a8e3  InterVariable-4.001.woff2
f342ca6c3f2597e6c0fcd84b3f3ed64d3ce5bdb6d0af19d190d645a558b1cf29  CommitMono-1.143.woff2
```

The browser loads fonts on demand. Each `@font-face` in `src/index.css` uses
`font-display: swap` so text stays visible while fonts load. Tailwind uses the
`--font-sans` and `--font-mono` stacks from that file.

Keep filenames versioned when replacing binaries. For usage rules,
see the [console typography contract](../../README.md#interface-typography).
