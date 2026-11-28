package straps.message.android

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.os.Bundle
import android.view.WindowManager
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import straps.message.EndpointClient
import straps.message.EndpointStore
import straps.message.InboxEntry
import straps.message.Message
import straps.message.Pairing
import java.util.concurrent.Executors

class MainActivity : Activity() {
    companion object {
        private val worker = Executors.newSingleThreadExecutor()
        private var client: EndpointClient? = null
        @Volatile private var restartRequired = false
        private var pendingUri: android.net.Uri? = null
        private var pendingBytes: ByteArray? = null
    }
    private lateinit var status: TextView
    private lateinit var inbox: LinearLayout
    private lateinit var composer: EditText
    private lateinit var importButton: Button
    private val controls = mutableListOf<Button>()
    private var replyTo: String? = null
    private var busy = true
    private var ready = false
    @Volatile private var foreground = false
    private var confirmation: AlertDialog? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.setFlags(WindowManager.LayoutParams.FLAG_SECURE, WindowManager.LayoutParams.FLAG_SECURE)
        val layout = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(24, 24, 24, 24) }
        status = TextView(this).apply { text = "Opening private state" }
        layout.addView(status)
        importButton = button(layout, "Import pairing document") {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
            }, 1)
        }
        button(layout, "Refresh inbox") { perform { client!!.receive(); "Refresh finished" } }
        button(layout, "Retry saved submission") { perform { client!!.retry(); "Retry finished" } }
        val scroll = ScrollView(this)
        inbox = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        scroll.addView(inbox)
        layout.addView(scroll, LinearLayout.LayoutParams(-1, 0, 1f))
        composer = EditText(this).apply {
            hint = "Reply text"
            minLines = 3
            isSaveEnabled = false
            inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            imeOptions = android.view.inputmethod.EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        }
        layout.addView(composer)
        button(layout, "Send reply") {
            val target = replyTo
            if (target == null) status.text = "Select an inbox message to reply" else {
                val text = composer.text.toString()
                perform { client!!.send(Message(text, target)); "Reply submitted" }
            }
        }
        setContentView(layout)
        controls.forEach { it.isEnabled = false }
        worker.execute {
            try {
                if (client == null) {
                    val storage = WrappedState(applicationContext)
                    client = EndpointClient(object : EndpointStore {
                        override fun load(): ByteArray? = storage.load()
                        override fun save(state: ByteArray) = storage.save(state)
                    })
                }
                update("Ready")
            } catch (failure: Exception) { update("State unavailable; no network enabled (${failure.javaClass.simpleName})") }
        }
    }

    override fun onStart() { super.onStart(); foreground = true; consumeImport() }
    override fun onResume() {
        super.onResume()
        if (restartRequired) showRestartRequired()
    }
    override fun onStop() {
        foreground = false
        confirmation?.dismiss()
        confirmation = null
        super.onStop()
    }

    private fun button(layout: LinearLayout, label: String, action: () -> Unit): Button = Button(this).apply {
        text = label
        setOnClickListener { if (!busy && !restartRequired && this@MainActivity.foreground) action() }
        controls.add(this)
        layout.addView(this)
    }

    private fun perform(action: () -> String) {
        if (busy || !ready || !foreground || restartRequired) return
        busy = true
        controls.forEach { it.isEnabled = false }
        status.text = "Working"
        worker.execute {
            try {
                if (!restartRequired && foreground && !isDestroyed) update(action()) else update("Operation cancelled before starting")
            }
            catch (failure: Exception) { update("Operation failed (${failure.javaClass.simpleName}); retry saved submission if needed") }
        }
    }

    private fun update(message: String) {
        val endpoint = client
        val snapshot: Pair<Pairing?, List<InboxEntry>>? = if (restartRequired || endpoint == null) null else try {
            val pairing = endpoint.pairing()
            require(pairing?.role != "editor")
            pairing to if (pairing != null) endpoint.inbox() else emptyList()
        } catch (_: Exception) {
            restartRequired = true
            null
        }
        val pairing = snapshot?.first
        runOnUiThread {
            if (isDestroyed) return@runOnUiThread
            if (restartRequired) {
                showRestartRequired()
                return@runOnUiThread
            }
            ready = snapshot != null
            busy = false
            status.text = message
            controls.forEach { it.isEnabled = ready && pairing != null }
            importButton.isEnabled = ready && pairing == null
            consumeImport()
            inbox.removeAllViews()
            pairing?.let { inbox.addView(TextView(this).apply { text = "${it.origin}\nPair ${it.pair}" }) }
            snapshot?.second.orEmpty().forEach { entry ->
                inbox.addView(TextView(this).apply { text = "${entry.mid}\n${entry.message.text}"; setTextIsSelectable(true) })
                inbox.addView(Button(this).apply {
                    text = "Reply to ${entry.mid}"
                    setOnClickListener {
                        if (!busy && !restartRequired) { replyTo = entry.mid; composer.hint = "Reply to ${entry.mid}"; composer.requestFocus() }
                    }
                })
            }
        }
    }

    private fun showRestartRequired() {
        ready = false
        controls.forEach { it.isEnabled = false }
        composer.isEnabled = false
        inbox.removeAllViews()
        confirmation?.dismiss()
        confirmation = null
        pendingUri = null
        pendingBytes = null
        status.text = "Private state unavailable. Force stop Straps Messages in Android settings, then reopen it."
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        val uri = data?.data ?: return
        if (requestCode != 1 || resultCode != RESULT_OK || restartRequired) return
        pendingUri = uri
        consumeImport()
    }

    private fun consumeImport() {
        if (busy || !ready || !foreground || isDestroyed || restartRequired || confirmation != null) return
        pendingUri?.let { uri ->
            perform {
                pendingUri = null
                pendingBytes = contentResolver.openInputStream(uri)!!.use { PairingDocument.read(it) }
                "Review pairing identity"
            }
            return
        }
        val bytes = pendingBytes ?: return
        val preview = PairingDocument.preview(bytes)
        confirmation = AlertDialog.Builder(this)
            .setTitle("Confirm trusted pairing")
            .setMessage("Relay: ${preview.origin}\nPair: ${preview.pair}\n\nVerify both through your trusted provisioning channel. The file contains secret keys.")
            .setNegativeButton("Cancel") { _, _ -> pendingBytes = null; confirmation = null }
            .setOnCancelListener { pendingBytes = null; confirmation = null }
            .setPositiveButton("Import") { _, _ ->
                confirmation = null
                pendingBytes = null
                perform {
                    check(client!!.pairing() == null)
                    client!!.importPair(bytes)
                    "Pairing imported"
                }
            }.show()
    }

}
