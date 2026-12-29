// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.net.Uri
import android.net.http.SslError
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.webkit.CookieManager
import android.webkit.HttpAuthHandler
import android.webkit.RenderProcessGoneDetail
import android.webkit.SslErrorHandler
import android.webkit.URLUtil
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebStorage
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.webkit.ProfileStore
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import com.voltget.android.R
import com.voltget.android.core.Blocklist
import com.voltget.android.core.Page
import com.voltget.android.core.Prefs
import com.voltget.android.core.WebData
import java.io.ByteArrayInputStream
import org.json.JSONObject

/** One open page. Its view is made when it is first shown and may be taken away again for memory. */
@Stable
class Tab internal constructor(val id: Int, /** Its own cookies, gone with the last private tab; never in the history. */ val private: Boolean, url: String = "", title: String = "") {
    var url by mutableStateOf(url)
    var title by mutableStateOf(title)
    var progress by mutableIntStateOf(100)
    var canBack by mutableStateOf(false)
    var canForward by mutableStateOf(false)
    var desktop by mutableStateOf(false)

    /** Video and sound this page has asked for, newest first. */
    var media by mutableStateOf<List<Media>>(emptyList())

    /** Asked for since the last page was: `onPageStarted` comes later than a quick page's first requests. */
    internal var coming: List<Media>? = null

    internal var view: WebView? = null

    /** What a view taken away for memory knew: its way back and forward. */
    internal var kept: Bundle? = null
    internal var used = 0L

    /** The host this page is on, for the browser's own threads; and the one of the page that opened it. */
    @Volatile internal var host: String? = null
    @Volatile internal var opener: String? = null
    internal var openerUrl: String? = null
    internal var openedBy: Tab? = null

    /** The address the last form was sent to. */
    @Volatile internal var posted: String? = null

    /** Host, name and password just typed into a server's sign-in window, until it is known for which address. */
    internal var typed: Triple<String, String, String>? = null

    val label get() = title.ifBlank { host(url) }
}

/**
 * The in-app browser: for a download that needs the site's sign-in or its own button. It is Android's own WebView; a
 * page gets nothing of the app's (no script interface, no files but those the person picks, no other app's content).
 */
@Stable
class BrowserState(private val context: Context, val go: Go) {
    private val prefs = Prefs.of(context)
    private val main = Handler(Looper.getMainLooper())
    val data = WebData.of(context)
    private val blocked = Blocklist.of(context)
    private var nextId = 1
    private var clock = 0L

    val tabs = mutableStateListOf<Tab>()
    var tab by mutableStateOf(Tab(0, false))
        private set

    /**
     * Private tabs need a cookie jar of their own, which only a recent WebView has. Without one there are none. Asked
     * when first needed: the question alone loads the whole of WebView.
     */
    val canPrivate by lazy { runCatching { WebViewFeature.isFeatureSupported(WebViewFeature.MULTI_PROFILE) }.getOrDefault(false) }

    init {
        for (p in data.tabs) tabs += Tab(nextId++, false, p.url, p.title)
        if (tabs.isEmpty()) tabs += Tab(nextId++, false)
        tab = tabs[data.shown.coerceIn(tabs.indices)]
    }

    /** What the page plays is shown whole, under it. */
    var choosing by mutableStateOf(false)

    /** An address is being typed: the page's own things step back. */
    var typing by mutableStateOf(false)

    /** A film or a game that fills the screen. */
    var full by mutableStateOf<View?>(null)
        private set
    private var fullGone: WebChromeClient.CustomViewCallback? = null

    /** A link or picture pressed for long. */
    data class Held(val link: String?, val image: String?)

    var held by mutableStateOf<Held?>(null)

    /** The server of a page asks for a name and a password. */
    internal class SignIn(val host: String, val handler: HttpAuthHandler)

    internal var signIn by mutableStateOf<SignIn?>(null)

    /** Set by the screen: shows Android's file picker. */
    internal var pickFiles: ((Intent) -> Boolean)? = null
    private var files: ValueCallback<Array<Uri>>? = null

    /** What the person typed for a server's own sign-in window, for its downloads; in memory only, by [site]. */
    private val logins = HashMap<String, Pair<String, String>>()

    val url get() = tab.url
    val canBack get() = full != null || tab.canBack

    /** One touch or typed address, one download: a page cannot open the sheet again and again by itself. */
    private var mayOffer = false

    private fun offer(d: Draft) {
        if (mayOffer && go.offer(d)) mayOffer = false
    }

    // ── tabs ──

    fun open(url: String = "", private: Boolean = false): Tab {
        val t = Tab(nextId++, private && canPrivate, url)
        if (url.isNotEmpty()) t.host = host(url)
        tabs.add(tabs.indexOf(tab) + 1, t)
        show(t)
        return t
    }

    fun show(t: Tab) {
        leaveFull()
        if (t !== tab) tab.view?.onPause()
        tab = t
        t.used = ++clock
        // Few live pages at once: each is a process of its own, and the downloads need the memory more.
        tabs.filter { it.view != null && it !== t }.sortedByDescending { it.used }.drop(LIVE - 1).forEach(::rest)
        keep()
    }

    private fun rest(t: Tab) {
        val v = t.view ?: return
        t.kept = Bundle().also { v.saveState(it) }
        t.media = emptyList()
        end(t)
    }

    private fun end(t: Tab) {
        val v = t.view ?: return
        if (t.private) v.clearCache(true)
        t.view = null
        (v.parent as? ViewGroup)?.removeView(v)
        v.destroy()
    }

    fun close(t: Tab) {
        val at = tabs.indexOf(t)
        if (at < 0) return
        end(t)
        tabs.removeAt(at)
        if (tabs.isEmpty()) tabs += Tab(nextId++, false)
        if (t === tab) show(tabs[(at - 1).coerceIn(tabs.indices)])
        tabs.forEach { if (it.openedBy === t) it.openedBy = null }
        if (t.private && tabs.none { it.private }) forgetPrivate()
        keep()
    }

    fun closeAll() {
        tabs.forEach(::end)
        tabs.clear()
        tabs += Tab(nextId++, false)
        show(tabs[0])
        forgetPrivate()
    }

    /**
     * The next private tabs get a jar that was never used, and the old one is emptied. Deleted it cannot be before the
     * app's next start: Android keeps one that was in use.
     */
    private fun forgetPrivate() {
        logins.keys.removeAll { it.startsWith(PRIVATE) }
        val old = jar
        jar = newJar()
        // Not while a view of it is still going.
        main.post { empty(old) }
    }

    private fun empty(old: String) {
        if (!canPrivate) return
        runCatching {
            ProfileStore.getInstance().getProfile(old)?.run {
                cookieManager.removeAllCookies(null)
                cookieManager.flush()
                webStorage.deleteAllData()
            }
        }
    }

    private var jar = newJar()
    private fun newJar() = PRIVATE + java.util.UUID.randomUUID()

    /** What private tabs left the last time, before any jar of this time is in use. */
    private fun sweep() {
        if (!canPrivate) return
        runCatching {
            val store = ProfileStore.getInstance()
            for (name in store.allProfileNames) if (name.startsWith(PRIVATE) && name != jar) runCatching { store.deleteProfile(name) }
        }
    }

    private var swept = false

    private fun keep() {
        val open = tabs.filter { !it.private && it.url.isNotEmpty() && it.url.length <= WebData.LONGEST }
        data.keepTabs(open.map { Page(it.url, it.title) }, open.indexOf(tab).coerceAtLeast(0))
    }

    // ── one page ──

    fun load(typed: String) {
        val text = typed.trim()
        if (text.isEmpty()) return
        val target = when {
            URLUtil.isHttpUrl(text) || URLUtil.isHttpsUrl(text) -> text
            Links.find(text).size == 1 && Links.find(text)[0] == text -> return go.add(Draft(text))
            ' ' !in text && text.contains('.') && !text.endsWith('.') -> "https://$text"
            else -> Search.of(prefs.search).address + java.net.URLEncoder.encode(text, "UTF-8")
        }
        tab.url = target
        mayOffer = true
        tab.view?.loadUrl(target)
    }

    fun back() {
        if (full != null) leaveFull() else tab.view?.goBack()
    }

    private fun cookies(t: Tab): CookieManager =
        if (t.private) ProfileStore.getInstance().getOrCreateProfile(jar).cookieManager else CookieManager.getInstance()

    fun attach(t: Tab, activity: Context): WebView {
        val w = t.view ?: make(t, activity).also { w ->
            val bundle = t.kept
            t.kept = null
            if ((bundle == null || w.restoreState(bundle) == null) && t.url.isNotEmpty()) w.loadUrl(t.url)
        }
        w.onResume()
        return w
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun make(t: Tab, activity: Context): WebView {
        if (!swept) {
            swept = true
            sweep()
        }
        val w = WebView(activity)
        if (t.private) WebViewCompat.setProfile(w, jar)
        t.view = w
        t.used = ++clock
        w.layoutParams = ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT)
        w.settings.apply {
            javaScriptEnabled = true
            domStorageEnabled = true
            allowFileAccess = false
            allowContentAccess = false
            javaScriptCanOpenWindowsAutomatically = false
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            setSupportZoom(true)
            builtInZoomControls = true
            displayZoomControls = false
            useWideViewPort = true
            loadWithOverviewMode = true
            setSupportMultipleWindows(true)
            setGeolocationEnabled(false)
            if (t.desktop) userAgentString = desktopAgent(userAgentString)
        }
        cookies(t).setAcceptThirdPartyCookies(w, false)
        w.webViewClient = Client(t)
        w.webChromeClient = Chrome(t)
        w.setDownloadListener { link, agent, disposition, mime, _ ->
            take(t, link, agent, disposition, mime)
            // A window that was opened only to start a download has nothing to show.
            val needed = t.openedBy?.view == null && (link.startsWith("blob:", true) || link.startsWith("data:", true))
            if (t.openerUrl != null && !needed && !w.canGoBack() && (t.url.isEmpty() || t.url == link)) close(t)
        }
        @SuppressLint("ClickableViewAccessibility") // Only looks: the page gets every touch, and a click made without one comes as a key.
        w.setOnTouchListener { _, e ->
            if (e.actionMasked == MotionEvent.ACTION_DOWN) mayOffer = true
            false
        }
        w.setOnKeyListener { _, _, e ->
            if (e.action == KeyEvent.ACTION_DOWN) mayOffer = true
            false
        }
        w.setOnLongClickListener { hold(w) }
        return w
    }

    private fun hold(w: WebView): Boolean {
        val hit = w.hitTestResult
        val extra = hit.extra?.takeIf { URLUtil.isNetworkUrl(it) } ?: return false
        when (hit.type) {
            WebView.HitTestResult.SRC_ANCHOR_TYPE -> held = Held(extra, null)
            WebView.HitTestResult.IMAGE_TYPE -> held = Held(null, extra)
            // The picture is known now; the link around it is asked of the page.
            WebView.HitTestResult.SRC_IMAGE_ANCHOR_TYPE -> w.requestFocusNodeHref(
                Handler(Looper.getMainLooper()) { m -> held = Held(m.data.getString("url")?.takeIf { URLUtil.isNetworkUrl(it) }, extra); true }.obtainMessage(),
            )
            else -> return false
        }
        return true
    }

    fun setDesktop(on: Boolean) {
        tab.desktop = on
        val w = tab.view ?: return
        w.settings.userAgentString = if (on) desktopAgent(WebSettings.getDefaultUserAgent(context)) else null
        w.reload()
    }

    // ── what leaves the browser ──

    /** What a page's media is asked for with: its own address and cookies, as the page did. */
    fun pageOf(m: Media): JSONObject = JSONObject()
        .put("url", m.url).put("kind", m.kind).putOpt("cookie", cookies(tab).getCookie(m.url))

    fun pageContext(): JSONObject = JSONObject()
        .put("page_url", tab.view?.url ?: url).putOpt("page_title", tab.view?.title?.takeIf { it.isNotBlank() })
        .putOpt("cookie", cookies(tab).getCookie(tab.view?.url ?: url)).putOpt("user_agent", tab.view?.settings?.userAgentString)
        .put("private", tab.private).put("browser", "VoltGet")

    /** The person chose this one themselves. */
    fun takeLink(link: String) = take(tab, link, tab.view?.settings?.userAgentString, null, null, go::add)

    /** Hand a download to the add sheet as this page would have asked for it: its cookies, its address, its browser. */
    private fun take(t: Tab, link: String, agent: String?, disposition: String?, mime: String?, hand: (Draft) -> Unit = ::offer) {
        when {
            link.startsWith("blob:", true) || link.startsWith("data:", true) -> {
                if (!mayOffer) return
                mayOffer = false
                // Made by the page that opened this window, which is gone in a moment: that page is asked for it.
                val v = t.openedBy?.view ?: t.view ?: return
                go.withStorage { PageFile.save(context, v, link, mime, go) }
            }
            !URLUtil.isNetworkUrl(link) -> go.say(R.string.error_source_needs_browser)
            // The answer to a form: asking for the address again gives something else.
            link == t.posted -> go.say(R.string.browser_posted)
            else -> {
                typedFor(t, link)
                val login = site(link)?.let { logins[key(t, it)] }
                hand(
                    Draft(
                        link, source = "browser_handoff",
                        name = disposition?.let { URLUtil.guessFileName(link, it, mime) },
                        mime = mime?.takeIf { it.isNotBlank() },
                        cookie = cookies(t).getCookie(link),
                        referer = (t.view?.url ?: t.openerUrl)?.takeIf { URLUtil.isNetworkUrl(it) },
                        userAgent = agent, user = login?.first, password = login?.second, private = t.private,
                    ),
                )
            }
        }
    }

    /** The page came, or a download: what was typed before it is for that address, whatever led to it. */
    private fun typedFor(t: Tab, link: String) {
        val (host, user, password) = t.typed ?: return
        t.typed = null
        if (Uri.parse(link).host.equals(host, true)) site(link)?.let { logins[key(t, it)] = user to password }
    }

    private fun key(t: Tab, site: String) = (if (t.private) PRIVATE else "") + site

    /** Scheme, host and port: what was typed for one of them is not for another. */
    private fun site(link: String): String? = Uri.parse(link).run { if (scheme == null || host == null) null else "$scheme://$host:$port".lowercase() }

    fun answerSignIn(user: String?, password: String?) {
        val s = signIn ?: return
        signIn = null
        if (user == null || password == null) return s.handler.cancel()
        tab.typed = Triple(s.host.substringBefore(':'), user, password)
        s.handler.proceed(user, password)
    }

    fun picked(uris: Array<Uri>?) {
        files?.onReceiveValue(uris)
        files = null
    }

    fun leaveFull() {
        if (full == null) return
        full = null
        fullGone?.onCustomViewHidden()
        fullGone = null
    }

    fun clear() {
        CookieManager.getInstance().removeAllCookies(null)
        WebStorage.getInstance().deleteAllData()
        val spare = if (tab.view == null) WebView(context) else null
        (spare ?: tab.view)?.apply {
            clearCache(true)
            clearFormData()
        }
        spare?.destroy()
        closeAll()
        logins.clear()
        data.clear()
        go.say(R.string.browser_cleared)
    }

    fun destroy() {
        picked(null)
        val private = tabs.any { it.private }
        tabs.forEach(::end)
        if (private) forgetPrivate()
    }

    private inner class Chrome(private val t: Tab) : WebChromeClient() {
        override fun onProgressChanged(v: WebView, p: Int) {
            t.progress = p
        }

        override fun onReceivedTitle(v: WebView, title: String?) {
            t.title = title.orEmpty()
            val u = v.url
            if (!t.private && title != null && u != null && URLUtil.isNetworkUrl(u)) data.visited(u, title)
            keep()
        }

        /** A link that opens a window of its own opens a tab, and only on the person's touch. */
        override fun onCreateWindow(v: WebView, dialog: Boolean, gesture: Boolean, result: Message): Boolean {
            if (!gesture || tabs.size >= MOST) return false
            // A file the page made, behind a link with `target=_blank`: the window would stay empty, as Android does not
            // hand it what only this page may read.
            val touched = v.hitTestResult.takeIf { it.type == WebView.HitTestResult.SRC_ANCHOR_TYPE }?.extra
            if (touched != null && (touched.startsWith("blob:", true) || touched.startsWith("data:", true))) {
                take(t, touched, null, null, null)
                return false
            }
            val fresh = Tab(nextId++, t.private)
            fresh.opener = t.host
            fresh.openerUrl = t.url
            fresh.openedBy = t
            val w = make(fresh, v.context)
            tabs.add(tabs.indexOf(t) + 1, fresh)
            (result.obj as WebView.WebViewTransport).webView = w
            result.sendToTarget()
            show(fresh)
            return true
        }

        override fun onCloseWindow(v: WebView) = close(t)

        override fun onShowFileChooser(v: WebView, answer: ValueCallback<Array<Uri>>, params: FileChooserParams): Boolean {
            picked(null)
            files = answer
            val many = params.mode == FileChooserParams.MODE_OPEN_MULTIPLE
            val shown = pickFiles?.invoke(params.createIntent().putExtra(Intent.EXTRA_ALLOW_MULTIPLE, many)) == true
            // On `false` Android answers the page; the callback must then not be used.
            if (!shown) files = null
            return shown
        }

        override fun onShowCustomView(v: View, callback: CustomViewCallback) {
            leaveFull()
            full = v
            fullGone = callback
        }

        override fun onHideCustomView() {
            full = null
            fullGone = null
        }
    }

    private inner class Client(private val t: Tab) : WebViewClient() {
        /** On the browser's own threads. A page loads exactly as it would have, but for the hosts that only advertise. */
        override fun shouldInterceptRequest(v: WebView, request: WebResourceRequest): WebResourceResponse? {
            val link = request.url.toString()
            if (request.isForMainFrame) {
                t.posted = link.takeIf { request.method == "POST" }
                main.post { t.coming = emptyList() }
                // A window an advertisement opened.
                if (prefs.blockAds && t.opener != null && blocked.blocks(request.url.host, t.opener)) {
                    main.post { close(t) }
                    return nothing()
                }
                return null
            }
            if (prefs.blockAds && blocked.blocks(request.url.host, t.host)) return nothing()
            val m = if (request.method != "GET") null else Media.of(link)
            if (m != null) main.post {
                t.media = t.media.with(m)
                t.coming = t.coming?.with(m)
            }
            return null
        }

        private fun List<Media>.with(m: Media) = if (any { it.url == m.url }) this else (listOf(m) + this).take(Media.LIMIT)

        private fun nothing() = WebResourceResponse("text/plain", "utf-8", 403, "Blocked", emptyMap(), ByteArrayInputStream(ByteArray(0)))

        override fun shouldOverrideUrlLoading(v: WebView, request: WebResourceRequest): Boolean {
            val link = request.url.toString()
            return when (request.url.scheme?.lowercase()) {
                "http", "https", "about" -> false
                "magnet", "ftp", "ftps" -> {
                    // Only on the person's tap: a page must not be able to open the sheet again and again.
                    if (request.hasGesture()) offer(Draft(link, source = "browser_handoff", referer = v.url ?: t.openerUrl, private = t.private))
                    // By the main thread's own queue: a view that was never shown keeps what is posted to it.
                    if (t.openerUrl != null && t.url.isEmpty()) main.post { close(t) }
                    true
                }
                // Another app (`intent:`, `market:`) is never opened from a page.
                else -> {
                    if (request.hasGesture()) go.say(R.string.browser_refused)
                    true
                }
            }
        }

        override fun onPageStarted(v: WebView, u: String, icon: Bitmap?) {
            t.media = t.coming.orEmpty()
            t.coming = null
            t.host = Uri.parse(u).host
            // It has a page of its own now, and what that page makes is asked of it.
            if (URLUtil.isNetworkUrl(u)) t.openedBy = null
            seen(v, u)
        }

        override fun doUpdateVisitedHistory(v: WebView, u: String, reload: Boolean) {
            typedFor(t, u)
            seen(v, u)
            if (!reload && !t.private && URLUtil.isNetworkUrl(u)) data.visited(u, "")
        }

        private fun seen(v: WebView, u: String) {
            t.url = if (u == "about:blank") "" else u
            t.canBack = v.canGoBack()
            t.canForward = v.canGoForward()
            keep()
        }

        override fun onReceivedHttpAuthRequest(v: WebView, handler: HttpAuthHandler, host: String, realm: String) {
            if (t !== tab || signIn != null) return handler.cancel()
            signIn = SignIn(host, handler)
        }

        /**
         * The page's own process ended: it crashed, or Android took its memory. Unanswered, Android ends VoltGet with
         * it, downloads and all. Only this view is lost; the next address gets a new one.
         */
        override fun onRenderProcessGone(v: WebView, detail: RenderProcessGoneDetail): Boolean {
            if (v === t.view) {
                t.view = null
                t.kept = null
                t.media = emptyList()
                t.progress = 100
                t.canBack = false
                t.canForward = false
                // One that was not looked at loads again when it is; the shown one might only crash again.
                if (t === tab) {
                    t.url = ""
                    t.title = ""
                    choosing = false
                    leaveFull()
                    go.say(R.string.browser_page_gone)
                }
            }
            (v.parent as? ViewGroup)?.removeView(v)
            v.destroy()
            return true
        }

        // The connection is not made, and there is no button to make it all the same.
        override fun onReceivedSslError(v: WebView, handler: SslErrorHandler, error: SslError) {
            handler.cancel()
            if (error.url == v.url || error.url == t.url) go.say(R.string.error_tls_failed)
        }
    }

    companion object {
        private const val PRIVATE = "private"
        private const val LIVE = 4
        private const val MOST = 50

        /** The same browser, saying it is on a computer. */
        internal fun desktopAgent(agent: String) =
            agent.replace(Regex("\\(Linux; Android[^)]*\\)"), "(X11; Linux x86_64)").replace(" Mobile", "").replace(Regex(" Version/\\S+"), "")
    }
}

enum class Search(val label: String, val address: String) {
    /** The default: it keeps no profile of who asks. */
    DuckDuckGo("DuckDuckGo", "https://duckduckgo.com/?q="),
    Google("Google", "https://www.google.com/search?q="),
    Bing("Bing", "https://www.bing.com/search?q="),
    Brave("Brave", "https://search.brave.com/search?q="),
    Startpage("Startpage", "https://www.startpage.com/do/search?q="),
    Yandex("Yandex", "https://yandex.com/search/?text=");

    companion object {
        fun of(name: String) = entries.firstOrNull { it.name == name } ?: DuckDuckGo
    }
}

/** Media a page asked for, told by its address alone. */
data class Media(val url: String, /** The engine's `MediaCandidateKind`. */ val kind: String) {
    val stream get() = kind == "hls" || kind == "dash"
    val name get() = url.substringBefore('?').substringBefore('#').substringAfterLast('/')

    companion object {
        const val LIMIT = 20
        private val kinds = mapOf(
            "m3u8" to "hls", "mpd" to "dash", "mp4" to "video", "m4v" to "video", "webm" to "video", "mkv" to "video", "mov" to "video",
            "mp3" to "audio", "m4a" to "audio", "ogg" to "audio", "oga" to "audio", "opus" to "audio", "flac" to "audio", "wav" to "audio", "aac" to "audio",
        )

        /** Null for anything else, the pieces a stream is made of (`.ts`, `.m4s`) among it. */
        fun of(url: String): Media? {
            if (!url.startsWith("http://", true) && !url.startsWith("https://", true)) return null
            val path = url.substringBefore('?').substringBefore('#')
            return kinds[path.substringAfterLast('/').substringAfterLast('.', "").lowercase()]?.let { Media(url, it) }
        }
    }
}

internal fun host(url: String) = if (url.isEmpty()) "" else runCatching { java.net.URI(url).host }.getOrNull() ?: url
