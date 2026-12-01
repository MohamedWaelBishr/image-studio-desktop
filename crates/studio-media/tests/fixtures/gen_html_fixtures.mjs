// Regenerates html_to_text.json: golden outputs of the plugin's htmlToText.
//
//   node gen_html_fixtures.mjs /path/to/dsh-gpt-image-playground/lib/importer.js > html_to_text.json
//
// The Rust port (`studio_media::importer::html_to_text`) must reproduce every
// case byte for byte.
import { pathToFileURL } from 'node:url'

const source = process.argv[2]
if (!source) {
  console.error('usage: node gen_html_fixtures.mjs <importer.js>')
  process.exit(2)
}
const { htmlToText } = await import(pathToFileURL(source).href)

const hand = [
  '',
  'plain text only',
  '<html><head><title>  Hello &amp; welcome  </title></head><body><p>One</p><p>Two</p></body></html>',
  '<TITLE>Upper\n\ncase\ttitle</TITLE><BODY><P>Para<BR>line</P></BODY>',
  '<title>&nbsp;Spaced&#160;title&#xA0;</title><p>x</p>',
  '<script>var a = "<p>no</p>";</script><p>yes</p><style>p{color:red}</style>',
  '<SCRIPT type="x">alert(1)</script>after',
  '<script>never closed <p>text</p>',
  '<header><h1>Site</h1></header><main>Body</main></head>tail',
  '<noscript>enable js</noscript><svg><text>svg text</text></svg><template><p>t</p></template><iframe src=x>frame</iframe>ok',
  '<!-- a comment --><p>visible</p><!-- multi\nline -->',
  '<ul><li>one</li><li class="x">two</li><LI>three</LI></ul>',
  '<link rel="stylesheet" href="a.css"><p>link becomes a list item</p>',
  '<pre>pre text</pre><br/><br /><bring>x</bring>',
  '<h1>Heading</h1><h2>Sub</h2><h6>Six</h6><h7>seven</h7>',
  '<table><tr><td>a</td><td>b</td></tr><tr><td>c</td></tr></table>',
  '<section>s</section><article>a</article><div>d</div><div>e</div>',
  '&lt;b&gt; &quot;q&quot; &apos;a&apos; &mdash; &ndash; &hellip; &rsquo;&lsquo;&rdquo;&ldquo;',
  '&AMP; &Lt; &GT; &NBSP;x &unknown; &copy; &constructor; &toString; &amp',
  '&#65;&#x42;&#X43;&#0067;&#x1F600;&#0;&#x110000;&#99999999999999999999;&#xffffffffffffffff;',
  '&#xD83D;&#xDE00; pair from two entities',
  'a  b\t\tc\f\vd  e',
  'line1   \n   line2\n\n\n\n\nline3',
  '\r\nwindows\r\nlines\r\n',
  '   \n\n  leading and trailing  \n\n  ',
  '﻿ BOM and nbsp   around 　 ideographic   sep',
  '<p>Café 中文 😀 emoji</p>',
  '<a href="https://example.com">link</a> and <img src=x alt="pic"> image',
  '<p>unterminated <b',
  '<<p>>double<</p>>',
  'a > b and c < d but <not a tag',
  '<title></title><p>empty title</p>',
  '<title>first</title><title>second</title>',
  '<head><title>in head</title><meta charset=utf-8></head><body>body</body>',
  '<div>\n  <p>\n    Nested\n  </p>\n</div>\n<div>   </div>',
  '<p>&amp;lt; double escaped</p>',
  '<li>no list</li><li>end',
  '<title>Title with <b>bold</b></title>text',
  '<style>a</STYLE><Style>b</style>c',
  '<scriptx>weird</script>y',
  '<p>' + 'word '.repeat(50) + '</p>',
]

// Adversarial markup: scripts that fight the lazy matcher, entity corner
// cases, nested lists, CDATA, broken tags and non-ASCII text.
const adversarial = [
  '<script>document.write("</scr" + "ipt>")</script>visible',
  '<script>if (a < b && c > d) { x = "<p>" }</script>after',
  '<script type="text/template"><li>tpl</li></script><li>real</li>',
  '<script>one</script >two</script>three',
  '<script src="a.js"/><p>self-closed script eats this</p></script>tail',
  '<scr<script>ipt>x</script>y',
  '<SCRİPT>dotted capital</SCRİPT>z',
  '<ſcript>long s</script>k',
  '<style media="x">a>b{}</style ><p>styled</p>',
  '<head><style>h{}</style><title>T</title></head><body><head>again</head>body</body>',
  '<template><script>nested</script></template>after template',
  '<iframe srcdoc="<p>inner</p>"></iframe>frame done',
  '<svg><style>.c{}</style><script>s</script></svg>svg done',
  '<noscript><img src=x></noscript><NoScript>N</NOSCRIPT>ok',
  '<!-- <script> --><p>comment then script</p><!-- </script> -->',
  '<!--> not a comment --><p>a</p>',
  '<!---->empty<!-- -- -->',
  '<!-- unterminated comment <p>gone?</p>',
  '<![CDATA[ <p>cdata</p> & raw ]]>after cdata',
  '<?xml version="1.0"?><!DOCTYPE html><html><p>xml prolog</p></html>',
  '&amp;amp; &amp;#65; &#38;#65; &#x26;lt;',
  '&#65 no semicolon &#x42 &amp no semicolon &lt',
  '&#x00000000000000041; &#000000000000000000066; &#x0; &#00;',
  '&#1114111; &#1114112; &#x10FFFF; &#x10fffe;',
  '&#9; tab &#10; newline &#13; cr &#12; ff &#11; vt &#160; nbsp &#8232; ls',
  '<p>a&#10;&#10;&#10;&#10;b</p><p>c&#32;&#32;&#32;d</p>',
  '<title>&#10;&#9;Title&#8232;with&#12288;spaces&#10;</title>x',
  '&LT;&Gt;&QUOT;&ApOs;&HELLIP;&MDash; &Hellip;',
  '&;&#;&#x;&a1;&1a;&_;&amp-;',
  '&constructor; &Constructor; &CONSTRUCTOR; &proto; &__proto__; &valueof; &hasownproperty;',
  '<ul><li>a<ul><li>a1</li><li>a2<ol><li>deep</li></ol></li></ul></li><li>b</li></ul>',
  '<ol><li value=3>x<li>y<li>z</ol>',
  '<dl><dt>term</dt><dd>def</dd></dl><link><list>L</list><lix>X</lix>',
  '<table><tr><th>H</th></tr><tr><td><table><tr><td>inner</td></tr></table></td></tr></table>',
  '<p>broken <b>bold <i>italic</b> mixed</i></p>',
  '<p class="a>b">attr with gt</p>',
  "<p title='x > y'>single quoted gt</p>",
  '<div\n class="multi\nline"\n>multi-line tag</div\n>',
  '<br><br/><BR CLEAR=all><br\t/>',
  '< p>space after lt</p>',
  '<>empty tag<//>',
  'unclosed <div class="x" and text',
  '<p>tag at end<',
  '</p></div></li></h3></tr></section></article>',
  '<h1>h1</h1 ><h7>not heading</h7><h0>zero</h0>',
  '<p>Ünïcödé — “quotes” ‘single’ … 中文字符 日本語 한국어 العربية עברית</p>',
  '<p>emoji 👨‍👩‍👧‍👦 flags 🇺🇸 skin 👍🏽 math 𝔘𝔫𝔦</p>',
  '<p>combining é ä and ZWJ‍ ZWNJ‌</p>',
  '<p>NEL\u0085next LS next PS next</p>',
  '<p>  lead nbsp</p>　ideo　',
  '<title> em space\u0085nel﻿bom</title>x',
  '<p>tabs\t\t\tand\f\fform\v\vfeeds</p>',
  '\r\r\rcarriage\r\nmixed\n\r\nends',
  '<P>Upper</P><DIV>DIV</DIV><Li>Li</lI><bR>',
  '<pre>\n  keep   indent\n    more\n</pre>',
  '<textarea><p>text area</p></textarea>',
  '<a href="&amp;x=1&lt;">link&nbsp;text</a>',
  '<img alt="<p>alt</p>">after img',
  '<title>a</title><title>b</title><TITLE>c</title>',
  '<title>never closed title <p>body</p>',
  '<head><title>x</title>',
  '<script>' + 'a'.repeat(2000) + '<p>no close',
  '<li>'.repeat(30) + 'end',
  '<p>' + '&amp;'.repeat(40) + '</p>',
]

// Deterministic pseudo-random documents built from the pieces the converter cares about.
let seed = 0x2545f491
const rand = (n) => {
  seed ^= seed << 13
  seed ^= seed >>> 17
  seed ^= seed << 5
  return (seed >>> 0) % n
}
const pieces = [
  '<p>', '</p>', '<br>', '<BR/>', '<li>', '</li>', '<div class="a">', '</div>', '<h3>', '</h3>', '<tr>', '</tr>',
  '<script>x()</script>', '<style>.a{}</style>', '<!-- c -->', '<title>T &amp; t</title>', '<head><meta></head>',
  '<span>', '</span>', '<b>', '</b>', 'text', 'Word', ' ', '  ', '\t', '\n', '\n\n\n', '&amp;', '&nbsp;', '&#169;',
  '&#x263A;', '&bogus;', '&', '<', '>', ' ', ' ', '﻿', 'é', '日本', '🎉', '\r\n', '\f', '\v',
  '<svg><path/></svg>', '<section>', '</section>', '<article>', '</article>', '<noscript>n</noscript>', '<iframe></iframe>',
]
const generated = []
for (let i = 0; i < 120; i++) {
  let html = ''
  const count = 3 + rand(30)
  for (let j = 0; j < count; j++) html += pieces[rand(pieces.length)]
  generated.push(html)
}

const cases = [...hand, ...adversarial, ...generated].map((html) => ({ html, ...htmlToText(html) }))
process.stdout.write(JSON.stringify(cases, null, 1) + '\n')
