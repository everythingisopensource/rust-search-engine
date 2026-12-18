const form = document.querySelector("#search-form");
const input = document.querySelector("#query");
const clearButton = document.querySelector("#clear-button");
const crawlButton = document.querySelector("#crawl-button");
const firstRunCrawl = document.querySelector("#first-run-crawl");
const notice = document.querySelector("#notice");
const noticeMessage = document.querySelector("#notice-message");
const resultList = document.querySelector("#result-list");
const workspace = document.querySelector("#workspace");
const firstRun = document.querySelector("#first-run");
const emptyState = document.querySelector("#empty-state");
const pagination = document.querySelector("#pagination");

let page = 1;
let hasMore = false;
let activeQuery = "";
let indexedPages = 0;
let crawlToken = null;
let searchController = null;

function showNotice(message, tone = "info") {
  notice.dataset.tone = tone;
  noticeMessage.textContent = message;
  notice.hidden = false;
}

function hideNotice() {
  notice.hidden = true;
  noticeMessage.textContent = "";
}

function setApiStatus(online, message) {
  const dot = document.querySelector("#api-dot");
  dot.classList.toggle("is-online", online);
  dot.classList.toggle("is-offline", !online);
  document.querySelector("#api-status").textContent = message;
}

function updateIndexCount(count) {
  indexedPages = count;
  const formattedCount = count.toLocaleString();
  document.querySelector("#index-count").textContent =
    `${formattedCount} ${count === 1 ? "page" : "pages"}`;
  document.querySelector("#side-count").textContent = formattedCount;
  firstRun.hidden = count !== 0;
}

async function responseData(response) {
  let data;
  try {
    data = await response.json();
  } catch {
    throw new Error("The server returned an unreadable response.");
  }
  if (!response.ok) {
    throw new Error(data.error || `Request failed (${response.status}).`);
  }
  return data;
}

async function refreshIndex() {
  const response = await fetch("/api/health", { headers: { Accept: "application/json" } });
  const data = await responseData(response);
  if (typeof data.documents !== "number" || !Number.isFinite(data.documents)) {
    throw new Error("The index status response was invalid.");
  }
  updateIndexCount(data.documents);
  setApiStatus(true, "Connected to your index");
}

function makeSkeletons() {
  resultList.replaceChildren();
  resultList.classList.add("is-loading");
  for (let index = 0; index < 3; index += 1) {
    const card = document.createElement("article");
    card.className = "result-card";
    for (const width of ["short", "medium", ""]) {
      const line = document.createElement("div");
      line.className = `skeleton ${width}`.trim();
      card.append(line);
    }
    resultList.append(card);
  }
}

function makeResult(item) {
  if (!item || typeof item.url !== "string") {
    console.error("Search API returned a result without a URL.");
    return null;
  }

  let target;
  try {
    target = new URL(item.url);
  } catch {
    console.error("Search API returned an invalid result URL.");
    return null;
  }
  if (target.protocol !== "http:" && target.protocol !== "https:") {
    console.error("Search API returned a non-web result URL.");
    return null;
  }

  const article = document.createElement("article");
  article.className = "result-card";

  const source = document.createElement("div");
  source.className = "result-source";
  const avatar = document.createElement("span");
  avatar.className = "source-avatar";
  avatar.setAttribute("aria-hidden", "true");
  avatar.textContent = (target.hostname[0] || "?").toUpperCase();
  const sourceCopy = document.createElement("div");
  sourceCopy.className = "result-source-copy";
  const host = document.createElement("div");
  host.className = "result-host";
  host.textContent = target.hostname;
  const resultUrl = document.createElement("div");
  resultUrl.className = "result-url";
  resultUrl.textContent = target.pathname + target.search;
  sourceCopy.append(host, resultUrl);
  source.append(avatar, sourceCopy);

  const heading = document.createElement("h3");
  heading.className = "result-title";
  const link = document.createElement("a");
  link.href = target.href;
  link.target = "_blank";
  link.rel = "noopener noreferrer";
  link.textContent = typeof item.title === "string" && item.title.trim()
    ? item.title
    : target.hostname;
  heading.append(link);

  const excerpt = document.createElement("p");
  excerpt.className = "result-excerpt";
  excerpt.textContent = typeof item.excerpt === "string" ? item.excerpt : "";

  article.append(source, heading, excerpt);
  if (typeof item.category === "string" && item.category.trim()) {
    const category = document.createElement("span");
    category.className = "result-category";
    category.textContent = item.category;
    article.append(category);
  }
  return article;
}

function renderResults(data) {
  resultList.classList.remove("is-loading");
  resultList.replaceChildren();
  const results = Array.isArray(data.results) ? data.results : [];
  let renderedCount = 0;
  for (const item of results) {
    const result = makeResult(item);
    if (result) {
      resultList.append(result);
      renderedCount += 1;
    }
  }

  const total = Number.isFinite(data.total_results) ? data.total_results : renderedCount;
  document.querySelector("#result-total").textContent =
    `${total.toLocaleString()} ${total === 1 ? "page" : "pages"}`;
  document.querySelector("#results-title").textContent = `Results for “${activeQuery}”`;
  emptyState.hidden = renderedCount !== 0;
  if (renderedCount === 0) {
    document.querySelector("#empty-title").textContent =
      indexedPages === 0 ? "Your index is still empty" : "No matches this time";
    document.querySelector("#empty-message").textContent =
      indexedPages === 0
        ? "Build your index from your configured seed sites, then search the pages you choose."
        : "Try another phrase, use a title filter, or broaden your search.";
  }

  page = data.page;
  hasMore = Boolean(data.has_more);
  pagination.hidden = page <= 1 && !hasMore;
  document.querySelector("#previous-button").disabled = page <= 1;
  document.querySelector("#next-button").disabled = !hasMore;
  document.querySelector("#page-indicator").textContent = `Page ${page}`;
}

function setLoading() {
  document.body.classList.add("has-query");
  workspace.hidden = false;
  emptyState.hidden = true;
  pagination.hidden = true;
  document.querySelector("#results-title").textContent = "Searching…";
  document.querySelector("#result-total").textContent = "";
  makeSkeletons();
}

function updateAddress(query, requestedPage, push) {
  const params = new URLSearchParams({ q: query });
  if (requestedPage > 1) params.set("page", String(requestedPage));
  const address = `/?${params.toString()}`;
  if (push) history.pushState({ query, page: requestedPage }, "", address);
  else history.replaceState({ query, page: requestedPage }, "", address);
}

async function search(query = input.value.trim(), requestedPage = 1, pushHistory = true) {
  const normalizedQuery = query.trim();
  if (!normalizedQuery) {
    showNotice("Enter a phrase or a few terms to search your index.", "warning");
    input.focus();
    return;
  }
  if (normalizedQuery.length > 512) {
    showNotice("Queries can be up to 512 characters.", "warning");
    input.focus();
    return;
  }

  input.value = normalizedQuery;
  clearButton.hidden = false;
  activeQuery = normalizedQuery;
  setLoading();
  hideNotice();
  updateAddress(normalizedQuery, requestedPage, pushHistory);
  searchController?.abort();
  searchController = new AbortController();

  const params = new URLSearchParams({
    q: normalizedQuery,
    page: String(requestedPage),
    per_page: "10",
  });
  try {
    const response = await fetch(`/api/search?${params.toString()}`, {
      headers: { Accept: "application/json" },
      signal: searchController.signal,
    });
    const data = await responseData(response);
    if (data.query !== normalizedQuery || data.page !== requestedPage) {
      throw new Error("The search response did not match the requested query.");
    }
    renderResults(data);
  } catch (error) {
    if (error.name === "AbortError") return;
    resultList.classList.remove("is-loading");
    resultList.replaceChildren();
    workspace.hidden = false;
    emptyState.hidden = true;
    showNotice(error.message || "Search failed. Check the server and try again.", "error");
  }
}

async function requestCrawl() {
  const send = (token) => fetch("/api/crawl", {
    method: "POST",
    headers: token ? { Authorization: `Bearer ${token}` } : {},
  });
  let response = await send(crawlToken);
  if (response.status === 401 && crawlToken === null) {
    const token = window.prompt("Enter the administrator crawl token:");
    if (!token) throw new Error("A crawl API token is required.");
    crawlToken = token;
    response = await send(crawlToken);
    if (response.status === 401) crawlToken = null;
  }
  return responseData(response);
}

async function crawlIndex() {
  const buttons = [crawlButton, firstRunCrawl];
  for (const button of buttons) {
    button.disabled = true;
    button.setAttribute("aria-busy", "true");
  }
  crawlButton.querySelector("span").textContent = "Crawling…";
  showNotice("Checking seed sites and robots.txt before fetching pages…");
  try {
    const data = await requestCrawl();
    await refreshIndex();
    const warnings = Array.isArray(data.warnings) ? data.warnings : [];
    const summary =
      `Crawl finished: ${data.pages_indexed} pages indexed, ${data.pages_skipped} skipped; ${data.resources_processed} page or sitemap resources processed.`;
    showNotice(warnings.length ? `${summary} ${warnings.join(" ")}` : summary, warnings.length ? "warning" : "success");
    if (activeQuery) await search(activeQuery, 1, false);
  } catch (error) {
    showNotice(error.message || "Crawl failed. Check the seed file and server logs.", "error");
  } finally {
    for (const button of buttons) {
      button.disabled = false;
      button.removeAttribute("aria-busy");
    }
    crawlButton.querySelector("span").textContent = "Refresh index";
  }
}

form.addEventListener("submit", (event) => {
  event.preventDefault();
  search(input.value, 1);
});

input.addEventListener("input", () => {
  clearButton.hidden = input.value.length === 0;
});

clearButton.addEventListener("click", () => {
  input.value = "";
  clearButton.hidden = true;
  input.focus();
});

for (const button of document.querySelectorAll(".query-example")) {
  button.addEventListener("click", () => {
    input.value = button.dataset.query;
    search(input.value, 1);
  });
}

for (const button of [crawlButton, firstRunCrawl]) {
  button.addEventListener("click", crawlIndex);
}

document.querySelector("#notice-close").addEventListener("click", hideNotice);
document.querySelector("#previous-button").addEventListener("click", () => {
  if (page > 1) search(activeQuery, page - 1);
});
document.querySelector("#next-button").addEventListener("click", () => {
  if (hasMore) search(activeQuery, page + 1);
});

document.addEventListener("keydown", (event) => {
  if (
    event.key === "/" &&
    !event.ctrlKey &&
    !event.metaKey &&
    !event.altKey &&
    !["INPUT", "TEXTAREA"].includes(document.activeElement.tagName)
  ) {
    event.preventDefault();
    input.focus();
  }
});

window.addEventListener("popstate", () => {
  const params = new URLSearchParams(location.search);
  const query = params.get("q");
  if (query) {
    search(query, Number(params.get("page")) || 1, false);
  } else {
    searchController?.abort();
    activeQuery = "";
    input.value = "";
    clearButton.hidden = true;
    document.body.classList.remove("has-query");
    workspace.hidden = true;
    hideNotice();
  }
});

refreshIndex().catch((error) => {
  setApiStatus(false, "Index unavailable");
  showNotice(error.message || "Could not connect to the search service.", "error");
});

const initialParams = new URLSearchParams(location.search);
const initialQuery = initialParams.get("q");
if (initialQuery) {
  search(initialQuery, Number(initialParams.get("page")) || 1, false);
}
