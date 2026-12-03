# The built-in browser

[← Home](../index.md)

When you build a web page, you check the agent's work in a browser and come back to describe what's wrong. Solo puts the browser next to the terminal, and you point at the problem on the page itself and send it to the agent.

![The built-in browser: a local server running in the terminal on the left, the page open in Solo's browser on the right](../../../media/en/browser.png)

## Opening pages

- `ctrl`-click a web link in a terminal, the Markdown preview or the timeline. Local addresses (localhost, 127.0.0.1 and so on) open in Solo by default and the rest in the system browser; `ctrl-shift`-click opens a link the other way. Settings > Browser > **Open Links In** can send all links to one or the other.
- When a development server starts in a terminal (`npm run dev` and the like: the terminal printed a local address, and a program in that terminal listens on its port), a **localhost:5173 Preview** button appears at the right of the directory line above the input. It opens the page in Solo, or switches to the tab that already shows that server (also after the page went to another path); with several servers in one terminal it shows the latest, and the arrow beside it picks another. It goes when the server stops. Settings > Browser > **When a Dev Server Starts** can open the page by itself, or show nothing.
- **New Web Page** in the **+** menu of the editor's tab bar opens an empty tab in that pane, with the cursor in the address bar.
- Pages open in a tab of the editor area, next to the terminal, shown by the Microsoft Edge WebView2 runtime that comes with Windows 11.
- A page that is already open is switched to rather than opened again, and open pages come back after a restart.

## The toolbar

Back, forward, reload, the address (`5173` means `http://localhost:5173/`), desktop, tablet and phone viewports, **Pick**, **Screenshot**, and the `...` menu: developer tools (`f12`), find in page (`ctrl-f`), open in the system browser, copy address.

## Icons, address suggestions and zoom

- A tab shows the page's own icon, and a globe when it has none or is still loading.
- A long title (or the address, while the page has none) is cut with an ellipsis so the other tabs keep their room; hovering the tab shows the whole title and the address.
- Typing in the address bar lists the tabs that are open, then pages visited before (the most visited first, at most 8). `up` and `down` choose, `enter` opens, `esc` closes. The list is kept on this computer; Settings > Browser > **Clear Browsing History** deletes it.
- When a page is not at 100%, a button at the right end of the address bar shows the zoom; click it to go back to 100%. Each site remembers its own zoom.

## Comments on the page

1. Click **Pick**: the element under the mouse is outlined with its selector and size.
2. Click an element (the page's own click handlers don't run) and write your comment. Elements with comments get a number on the page; click it to change or delete the comment.
3. **Send to Agent · n** pastes all the comments into the prompt of the agent used last (without sending it); the arrow next to it lets you choose another agent.

Each comment comes with the element's selector, text, HTML, a few computed styles and the path of a screenshot of the element, so the agent knows exactly which part you mean. After a reload or a hot update, Solo finds the elements again by their selectors.

On a development page (Vite and the like) the comment box also shows the element's place in the source, such as `src/components/TodoItem.tsx:24 · TodoItem`; click it to open the file at that line. The agent gets the same line. This works with React, Vue (file only) and Svelte in development mode, and shows nothing on production builds.

## Page errors and screenshots

Console errors, uncaught exceptions (with file and line) and failed requests (status 4xx or 5xx, or a network error) are collected while the page is open, without a debugging port. A red count next to the address bar shows how many; click it for the list, then **Clear** or **Send to Agent**. Picked elements are sent with the errors too (the arrow next to **Send to Agent** has a switch for that).

**Screenshot** takes the visible area, the whole page, or an area you frame by dragging. The picture opens over the page: draw boxes, pen strokes, arrows and text, undo, write a note, and **Send to Agent** pastes the picture's path, the page's address, your note and the errors into the agent's prompt (without sending it). Pictures are kept in `%LOCALAPPDATA%\Solo\browser\shots` for a week.

## Letting agents use the browser

Claude Code and Codex in Solo's terminals can open pages in this browser, read them, click, type, take screenshots and read the console and network, while you watch. Nothing to install (no Node.js) and no debugging port.

- They work in tabs they open (in the editor area, with the agent's logo on the icon and browsing data of their own, so none of your logins) and in tabs you share: `⋯` menu > **Share with Agent**. Your other tabs are invisible to them.
- A banner under the toolbar says what the agent is doing; **Stop** takes the tab back at once.
- To look things up and read documentation, agents use `web_read`: the page is read without being shown, so no tab appears, and no website is asked about. Files that aren't web pages aren't downloaded.
- In tabs (`browser_open`), localhost and local files open without asking. Any other website asks first, once: **Deny**, **Allow Once** or **Always Allow This Site** (kept for the project).
- Settings > Browser: **Agents Can Use the Browser** (on), **Websites Agents Open** (ask for each site), and **Open Debugging Port** (off) for other tools that don't speak MCP: any program on this computer that finds the port controls the whole browser, signed-in pages included, so turn it on only while you need it.

See the [user guide](../../../guide/en.md#the-browser) for details.
