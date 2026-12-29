// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Intent
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.view.View
import android.view.ViewGroup
import android.webkit.WebView
import androidx.core.view.children
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import androidx.test.uiautomator.By
import androidx.test.uiautomator.BySelector
import androidx.test.uiautomator.Configurator
import androidx.test.uiautomator.StaleObjectException
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.UiObject2
import androidx.test.uiautomator.Until
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.Prefs
import java.io.ByteArrayOutputStream
import java.io.File
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.After
import org.junit.Before

/** The app's window on the device's screen, used as a person would. Needs the same origin as [EngineTest]. */
abstract class OnScreen {
    protected val instrumentation = InstrumentationRegistry.getInstrumentation()
    protected val context = instrumentation.targetContext
    protected val device = UiDevice.getInstance(instrumentation)
    protected val origin = InstrumentationRegistry.getArguments().getString("origin") ?: "10.0.2.2"

    /** A software-emulated device takes its time (`-e patience 300`, in seconds); a phone answers at once. */
    protected val patience = (InstrumentationRegistry.getArguments().getString("patience")?.toLong() ?: 60) * 1000

    /**
     * Compose tells only a real accessibility service what changed, so the tree this test was given before goes stale.
     * Setting the service's own description again is what makes Android forget it (UiAutomation.setServiceInfo).
     */
    protected fun find(what: BySelector): UiObject2 {
        val end = SystemClock.uptimeMillis() + patience
        while (SystemClock.uptimeMillis() < end) {
            instrumentation.uiAutomation.run { serviceInfo = serviceInfo }
            device.findObject(what)?.let { return it }
            SystemClock.sleep(300)
        }
        throw AssertionError("not on the screen: $what; ${left()}; the engine has ${Engine.downloads.value.values}")
    }

    /** What a missing element leaves to be looked at: a picture, the window's tree, and what the browser's page says of itself. */
    private fun left(): String = runCatching {
        val folder = File(context.getExternalFilesDir(null), "failed").apply { mkdirs() }
        val name = System.currentTimeMillis().toString()
        device.takeScreenshot(File(folder, "$name.png"))
        File(folder, "$name.xml").outputStream().use { device.dumpWindowHierarchy(it) }
        var page = "no page"
        instrumentation.runOnMainSync {
            ActivityLifecycleMonitorRegistry.getInstance().getActivitiesInStage(Stage.RESUMED).firstOrNull()?.let { web(it.window.decorView) }?.let {
                page = "page ${it.url} ${it.progress}%, title ${it.title}, content ${it.contentHeight}, view ${it.width}x${it.height} attached ${it.isAttachedToWindow}"
            }
        }
        "$name: $page"
    }.getOrElse { "nothing could be kept: $it" }

    protected fun gone(what: BySelector) {
        val end = SystemClock.uptimeMillis() + patience
        while (SystemClock.uptimeMillis() < end) {
            instrumentation.uiAutomation.run { serviceInfo = serviceInfo }
            if (!device.hasObject(what)) return
            SystemClock.sleep(300)
        }
        throw AssertionError("still on the screen: $what")
    }

    /** A finger held for longer than UiAutomator's own long click, which a slow device takes for a tap. */
    /** Held until it is chosen, which opens the menu too; "back" closes that and leaves it chosen. */
    protected fun choose(what: UiObject2) {
        hold(what)
        find(text(R.string.remove_from_list))
        device.pressBack()
        gone(text(R.string.remove_from_list))
        find(tag("chosen"))
    }

    protected fun hold(what: UiObject2) = what.visibleCenter.let { device.swipe(it.x, it.y, it.x, it.y, 400) }

    protected fun tag(tag: String) = By.res(tag)

    /** A place of the rail, which a short window keeps under More. */
    protected fun place(name: String) {
        find(tag("nav-Downloads")) // the app has opened: until then nothing is in the rail, and More would be opened in vain
        if (device.wait(Until.hasObject(tag("nav-$name")), 3_000) != true) find(tag("nav-more")).click()
        find(tag("nav-$name")).click()
    }

    /** Found and pressed; found again when the page was laid out anew in between. */
    protected fun press(what: BySelector) {
        repeat(4) { try { return find(what).click() } catch (_: StaleObjectException) { SystemClock.sleep(300) } }
        find(what).click()
    }

    /**
     * A download's Properties. On a phone a tap on its row shows the inspector, whose Properties button opens them; on a
     * wide screen they open beside the list at once.
     */
    protected fun properties(id: Long) {
        find(tag("download-$id")).click()
        device.wait(Until.findObject(By.res("inspector-properties")), 3_000)?.click()
        find(tag("detail-state"))
    }
    /** A torrent of one file of one piece: enough for the engine to read and list. */
    protected fun torrentBytes(name: String): ByteArray {
        val out = ByteArrayOutputStream()
        fun s(t: String) = out.write("${t.toByteArray().size}:$t".toByteArray())
        out.write("d4:infod".toByteArray())
        s("length"); out.write("i16384e".toByteArray())
        s("name"); s(name)
        s("piece length"); out.write("i16384e".toByteArray())
        s("pieces"); out.write("20:".toByteArray()); out.write(ByteArray(20) { (it * 7 + name.length).toByte() })
        out.write("ee".toByteArray())
        return out.toByteArray()
    }

    protected fun text(id: Int) = By.text(context.getString(id))

    @Before
    fun clean() {
        allowEverything()
        // While something downloads the window is never still, and waiting for that would outlast the download.
        Configurator.getInstance().waitForIdleTimeout = 500
        Engine.start(context)
        runBlocking {
            Engine.ready()
            for (id in Engine.downloads.value.keys) Engine.call("remove", "id" to id, "deleteFile" to true)
            for (r in Engine.schedule.value) Engine.call("remove_schedule_rule", "rule_id" to r.id)
            for (q in Engine.queues.value) if (q.id != com.voltget.android.core.MAIN_QUEUE) Engine.call("delete_queue", "queue" to q.id)
        }
        Prefs.of(context).apply {
            onlyCharging = false
            notWhenLow = false
        }
    }

    @After
    fun home() {
        device.pressHome()
    }

    protected fun open(intent: Intent) {
        context.startActivity(intent.setClass(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TASK))
        find(By.pkg(context.packageName).depth(0))
    }

    /** Down the page until [what] is on it, and clear of what lies over the page's end; then up, for what stands above. */
    protected fun scrollTo(what: BySelector): UiObject2 {
        val (low, high) = device.displayHeight * 2 / 3 to device.displayHeight / 3
        for (i in 0..31) {
            // The page's end is reached: what stands low there stands as high as it can.
            if (i == 16) device.findObject(what)?.let { return it }
            instrumentation.uiAutomation.run { serviceInfo = serviceInfo }
            device.findObject(what)?.takeIf { it.visibleCenter.y < device.displayHeight * 4 / 5 }?.let { return it }
            device.swipe(device.displayWidth / 2, if (i < 16) low else high, device.displayWidth / 2, if (i < 16) high else low, 25)
            SystemClock.sleep(500)
        }
        return find(what)
    }

    protected fun share(text: String) = open(Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text))

    protected fun browse(page: String) {
        open(Intent(Intent.ACTION_MAIN))
        find(tag("nav-Browser")).click()
        go(page)
    }

    protected fun go(page: String) {
        find(tag("address")).click()
        find(tag("address").focused(true)).text = page
        device.pressEnter()
    }

    protected fun page(act: WebView.() -> Unit) = instrumentation.runOnMainSync {
        web(ActivityLifecycleMonitorRegistry.getInstance().getActivitiesInStage(Stage.RESUMED).single().window.decorView)!!.act()
    }

    private fun web(v: View): WebView? = v as? WebView ?: (v as? ViewGroup)?.children?.firstNotNullOfOrNull(::web)

    protected fun shell(command: String): String =
        ParcelFileDescriptor.AutoCloseInputStream(instrumentation.uiAutomation.executeShellCommand(command)).use { it.readBytes().decodeToString() }

    protected fun create(port: Int, vararg more: Pair<String, Any>, limit: Int? = null): Long = runBlocking {
        val request = JSONObject().put("url", "http://$origin:$port/file").put("destination_dir", "").put("start_immediately", true)
            .put("policy", JSONObject().put("limit_bps", limit ?: JSONObject.NULL).put("interfaces", JSONObject().put("allowed", JSONArray()).put("exclude_metered", false)).put("strict_resume", JSONObject.NULL))
        more.forEach { (k, v) -> request.put(k, v) }
        (Engine.call("create", "request" to request, "byUser" to true) as Number).toLong()
    }

    protected fun until(id: Long, seconds: Long = 180, want: (Download) -> Boolean): Download = runBlocking {
        try {
            withTimeout(seconds * 1000) { Engine.downloads.map { it[id] }.first { it != null && want(it) }!! }
        } catch (e: kotlinx.coroutines.TimeoutCancellationException) {
            throw AssertionError("still ${Engine.downloads.value[id]}", e)
        }
    }
}
