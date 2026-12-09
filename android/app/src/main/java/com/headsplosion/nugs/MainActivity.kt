package com.headsplosion.nugs

import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.graphics.Paint
import android.net.Uri
import android.os.Bundle
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.drawscope.drawIntoCanvas
import androidx.compose.ui.graphics.drawscope.withTransform
import androidx.compose.ui.graphics.nativeCanvas
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.conflate
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONObject
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.max
import kotlin.math.min
import kotlin.math.sin

private val tabs = listOf("Crop", "Focus", "Presets", "Prep", "Stock", "Camera", "Film", "Print", "Scan", "Output")

class MainActivity : ComponentActivity() {
    private var shared by mutableStateOf<Uri?>(null)

    @Suppress("DEPRECATION")
    private fun take(intent: Intent) {
        if (intent.action == Intent.ACTION_SEND) shared = intent.getParcelableExtra(Intent.EXTRA_STREAM)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        take(intent)
    }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        take(intent)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme(primary = Color(0xFFD9482F), onPrimary = Color.White)) {
                Surface(Modifier.fillMaxSize()) { Screen(shared) }
            }
        }
    }
}

/** What a preview shows; a change to any of it develops again. */
private data class Focus(val x: Float, val y: Float, val aperture: Float)

private data class Shot(val source: File, val edit: Edit, val crop: Crop, val maxSide: Int = 1080, val focus: Focus? = null)

/** The engine runs one call at a time. */
private val engine = Mutex()

private fun request(catalog: Catalog, shot: Shot, maxSide: Int, preview: Boolean, depth: File?): String {
    val (_, edit, crop) = shot
    val frame = JSONObject()
        .put("ratio", ratios[crop.ratio].second.toDouble()).put("zoom", crop.zoom.toDouble())
        .put("angle", crop.angle.toDouble()).put("x", crop.x.toDouble()).put("y", crop.y.toDouble())
        .put("vertical", crop.vertical.toDouble()).put("horizontal", crop.horizontal.toDouble())
    val border = edit.border.takeIf { it.enabled && (preview || it.export) }
    return JSONObject()
        .put("film", edit.film).put("paper", edit.paper).put("max_side", maxSide).put("preview", preview)
        .put("crop", frame).put("grain", edit.grain.toDouble()).put("params", edit.params(catalog))
        .put("border", border?.request() ?: JSONObject.NULL)
        .put("fade", edit.fade.takeIf { it.enabled }?.request() ?: JSONObject.NULL)
        .put("focus", shot.focus?.takeIf { depth != null }?.let {
            JSONObject().put("depth", depth!!.path).put("x", it.x.toDouble()).put("y", it.y.toDouble())
                .put("aperture", it.aperture.toDouble())
        } ?: JSONObject.NULL)
        .toString()
}

private suspend fun call(work: () -> String): String = engine.withLock {
    val reply = withContext(Dispatchers.Default) { work() }
    if (!reply.startsWith("OK ")) error(reply.removePrefix("ERR "))
    reply.removePrefix("OK ")
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ComponentActivity.Screen(shared: Uri?) {
    val scope = rememberCoroutineScope()
    var data by remember { mutableStateOf<File?>(null) }
    var catalog by remember { mutableStateOf<Catalog?>(null) }
    val controls = remember { Controls(assets.open("controls.json").bufferedReader().use { it.readText() }) }
    var edit by remember { mutableStateOf(Edit("kodak_portra_400", "kodak_portra_endura")) }
    var source by remember { mutableStateOf<File?>(null) }
    var original by remember { mutableStateOf<Bitmap?>(null) }
    var preview by remember { mutableStateOf<Bitmap?>(null) }
    var crop by remember { mutableStateOf(Crop()) }
    var tab by remember { mutableIntStateOf(0) }
    var large by remember { mutableStateOf(false) }
    var view by remember { mutableStateOf(View()) }
    var depth by remember { mutableStateOf<DepthMap?>(null) }
    var point by remember { mutableStateOf<Offset?>(null) }
    var aperture by remember { mutableFloatStateOf(2.8f) }
    var blurOn by remember { mutableStateOf(false) }
    val depthFile = File(cacheDir, "depth.png")
    // Zoomed in, the preview develops at the export size, to show real detail.
    val detail by remember { derivedStateOf { view.zoom > 1.2f } }
    var busy by remember { mutableStateOf(false) }
    var rendering by remember { mutableStateOf(false) }
    var message by remember { mutableStateOf("Loading film data…") }

    fun run(block: suspend () -> Unit) {
        if (busy) return
        busy = true
        scope.launch {
            try { block() } catch (e: Throwable) { message = "Failed: ${e.message}" }
            busy = false
        }
    }

    LaunchedEffect(Unit) {
        try {
            val dir = withContext(Dispatchers.IO) { filmData(this@Screen) }
            data = dir
            catalog = Catalog(call { Engine.catalog(dir.path) })
            if (source == null) message = "Choose a photo to start."
        } catch (e: Throwable) {
            message = "Failed: ${e.message}"
        }
    }

    fun open(uri: Uri) = run {
        message = "Opening…"
        val file = withContext(Dispatchers.IO) { importPhoto(uri) }
        original = withContext(Dispatchers.IO) { load(file) }
        source = file
        preview = null
        crop = Crop()
        view = View()
        depth = null
        point = null
        blurOn = false
        tab = 0
        message = "Frame it on this tab; the others show the developed photo."
    }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { it?.let(::open) }
    LaunchedEffect(shared) { shared?.let(::open) }

    // Live preview: after each change develop the newest settings, skipping
    // any that were passed over while the last one rendered.
    LaunchedEffect(Unit) {
        snapshotFlow {
            val file = source
            val side = if (!detail) 1080 else if (large) 4096 else 2048
            val focus = if (blurOn && depth != null) point?.let { Focus(it.x, it.y, aperture) } else null
            if (file == null || catalog == null || tab == 0) null else Shot(file, edit, crop, side, focus)
        }.distinctUntilChanged().filterNotNull().conflate().collect { shot ->
            rendering = true
            try {
                val output = File(cacheDir, "preview.jpg")
                val made = request(catalog!!, shot, shot.maxSide, true, depthFile)
                message = call { Engine.develop(data!!.path, cacheDir.path, shot.source.path, output.path, made) }
                preview = withContext(Dispatchers.IO) { load(output, shot.maxSide) }
            } catch (e: Throwable) {
                message = "Failed: ${e.message}"
            }
            rendering = false
        }
    }

    fun change(new: Edit) { edit = new }
    fun adjust(new: Crop) { crop = new; preview = null; view = View() }

    fun balance() = run {
        val c = catalog ?: return@run
        val at = edit
        val reply = call { Engine.balance(data!!.path, at.film, at.paper, at.params(c).toString()) }
        val (m, y) = reply.split(" ").map { it.toDouble() }
        edit = edit.set("enlarger.m_filter_shift", m).set("enlarger.y_filter_shift", y)
        message = "Print balanced: magenta %.2f, yellow %.2f".format(m, y)
    }

    fun straighten(mode: String) = run {
        val file = source ?: return@run
        message = "Looking for straight lines…"
        val base = Math.round(crop.angle / 90f) * 90
        val reply = call { Engine.straighten(file.path, base.toString(), mode) }
        val (angle, vertical, horizontal) = reply.split(" ").map { it.toFloat() }
        adjust(crop.copy(angle = wrap(angle), vertical = vertical, horizontal = horizontal, x = 0f, y = 0f))
        message = "Straightened: rotate %.1f°, vertical %.1f°, horizontal %.1f°".format(angle - base, vertical, horizontal)
    }

    // The first tap reads the photo's depth, which takes a few seconds.
    fun focusOn(at: Offset) = run {
        val photo = original ?: return@run
        if (depth == null) {
            message = "Reading depth…"
            val found = withContext(Dispatchers.Default) {
                Depth.estimate(this@Screen, photo).also { it.save(depthFile) }
            }
            depth = found
        }
        point = at
        if (!blurOn) { blurOn = true; aperture = depth!!.suggest(at.x, at.y) }
        message = "Focus set. Tap elsewhere to refocus."
    }

    fun export() = run {
        val c = catalog ?: return@run
        val file = source ?: return@run
        message = "Developing full size…"
        val output = File(cacheDir, "developed.jpg")
        val focus = if (blurOn && depth != null) point?.let { Focus(it.x, it.y, aperture) } else null
        val made = request(c, Shot(file, edit, crop, focus = focus), if (large) 4096 else 2048, false, depthFile)
        val report = call { Engine.develop(data!!.path, cacheDir.path, file.path, output.path, made) }
        withContext(Dispatchers.IO) { save(output) }
        message = "Saved to Pictures/Nugs · $report"
    }

    Column(Modifier.safeDrawingPadding()) {
        Box(Modifier.fillMaxWidth().fillMaxHeight(0.45f).padding(horizontal = 16.dp), contentAlignment = Alignment.Center) {
            val developed = preview.takeIf { tab != 0 }
            if (developed != null) ZoomImage(
                developed, view,
                mark = point.takeIf { tab == tabs.indexOf("Focus") && blurOn },
                tap = if (tab == tabs.indexOf("Focus") && !busy) ({ at -> focusOn(at) }) else null,
            ) { view = it }
            else original?.let { CropEditor(it, crop, ::adjust) }
        }
        if (rendering || busy) LinearProgressIndicator(Modifier.fillMaxWidth())
        else Spacer(Modifier.height(4.dp))
        Row(Modifier.padding(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedButton(
                { picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly)) },
                Modifier.weight(1f), enabled = !busy,
            ) { Text("Choose photo") }
            Button(::export, Modifier.weight(1f), enabled = source != null && catalog != null && !busy) { Text("Save JPEG") }
        }
        Text(message, Modifier.padding(horizontal = 16.dp), style = MaterialTheme.typography.bodySmall)
        ScrollableTabRow(tab, edgePadding = 8.dp) {
            tabs.forEachIndexed { i, name -> Tab(tab == i, { tab = i }, text = { Text(name) }) }
        }
        // A new scroll position for each tab.
        key(tab) {
            Column(
                Modifier.weight(1f).verticalScroll(rememberScrollState()).padding(horizontal = 16.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                val c = catalog
                if (c != null) when (tabs[tab]) {
                    "Crop" -> if (original != null) {
                        Text("Drag to move, pinch to zoom, twist to rotate.", style = MaterialTheme.typography.bodySmall)
                        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            ratios.forEachIndexed { i, r ->
                                FilterChip(crop.ratio == i, { adjust(crop.copy(ratio = i, x = 0f, y = 0f)) }, { Text(r.first) })
                            }
                        }
                        Text("Auto straighten from the photo's lines")
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            listOf("level" to "Level", "vertical" to "Verticals", "full" to "Full").forEach { (mode, name) ->
                                OutlinedButton({ straighten(mode) }, enabled = !busy) { Text(name) }
                            }
                        }
                        Text("Rotate ${"%.1f".format(crop.angle)}°")
                        Slider(crop.angle, { adjust(crop.copy(angle = it)) }, valueRange = -180f..180f)
                        Dial("Vertical perspective", crop.vertical.toDouble(), -30.0, 30.0, 0.1, null) {
                            adjust(crop.copy(vertical = it.toFloat()))
                        }
                        Dial("Horizontal perspective", crop.horizontal.toDouble(), -30.0, 30.0, 0.1, null) {
                            adjust(crop.copy(horizontal = it.toFloat()))
                        }
                        Text("Zoom ${"%.2f".format(crop.zoom)}×")
                        Slider(crop.zoom, { adjust(crop.copy(zoom = it)) }, valueRange = 1f..6f)
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton({ adjust(crop.copy(angle = wrap(crop.angle + 90f))) }) { Text("Rotate 90°") }
                            OutlinedButton({ adjust(Crop()) }) { Text("Reset crop") }
                        }
                    }
                    "Focus" -> if (original == null) Text("Choose a photo first.") else {
                        Text("Tap the person or object to keep sharp. The rest blurs by how far it is from there, like a real lens.", style = MaterialTheme.typography.bodySmall)
                        Toggle("Lens blur", blurOn && depth != null) { on ->
                            if (on && point == null) message = "Tap the photo above to choose the focus."
                            else if (!on) blurOn = false else blurOn = true
                        }
                        Dial("Aperture f/%.1f".format(aperture), aperture.toDouble(), 1.4, 8.0, 0.1, null) { aperture = it.toFloat() }
                        Text("Wide (f/1.4) blurs the most; narrow (f/8) keeps more in focus.", style = MaterialTheme.typography.bodySmall)
                        OutlinedButton({ depth?.let { aperture = it.suggest(point!!.x, point!!.y) } }, enabled = depth != null && point != null) {
                            Text("Suggest an aperture")
                        }
                    }
                    "Presets" -> Presets(c, edit, ::change) { message = it }
                    "Prep" -> for (section in controls.prep) {
                        // RAW white balance is for camera RAW files only.
                        if (section.optBoolean("raw") && source?.extension?.lowercase() !in listOf("dng", "raf", "nef", "cr2", "cr3", "arw", "rw2", "orf")) continue
                        Heading(section.getString("title"))
                        ControlList(section.getJSONArray("controls").objects(), controls, c, edit, ::change, ::balance)
                    }
                    "Stock" -> {
                        FilmRoller(c.films, edit.film) { change(edit.choose(c, it)) }
                        StockPicker("Search films", c.films, edit.film) { change(edit.choose(c, it)) }
                        Toggle("Scan film directly", edit.flag(c, "io.scan_film")) { change(edit.set("io.scan_film", it)) }
                        if (!edit.flag(c, "io.scan_film")) {
                            StockPicker("Paper", c.papers, edit.paper) { change(edit.copy(paper = it)) }
                        }
                        OutlinedButton({ change(edit.reset(c)) }, Modifier.fillMaxWidth()) { Text("Reset adjustments") }
                    }
                    "Output" -> {
                        val fade = edit.fade
                        Heading("Edge fade")
                        Toggle("Fade an edge", fade.enabled) { change(edit.copy(fade = fade.copy(enabled = it))) }
                        if (fade.enabled) {
                            Text("Applied before the film look, so grain and halation sit on top of it.", style = MaterialTheme.typography.bodySmall)
                            Chips(listOf("bottom" to "Bottom", "top" to "Top", "left" to "Left", "right" to "Right"), fade.edge) {
                                change(edit.copy(fade = fade.copy(edge = it)))
                            }
                            Dial("Height (%)", fade.height * 100, 5.0, 80.0, 1.0, null) { change(edit.copy(fade = fade.copy(height = it / 100))) }
                            Dial("Strength (%)", fade.strength * 100, 5.0, 100.0, 1.0, null) { change(edit.copy(fade = fade.copy(strength = it / 100))) }
                            Chips(listOf("#000000" to "Black", "#1a0f08" to "Warm black", "#080d1a" to "Cool black"), fade.color) {
                                change(edit.copy(fade = fade.copy(color = it)))
                            }
                            var typed by remember(fade.color) { mutableStateOf(fade.color) }
                            OutlinedTextField(typed, {
                                typed = it
                                if (it.matches(Regex("#[0-9a-fA-F]{6}"))) change(edit.copy(fade = fade.copy(color = it.lowercase())))
                            }, label = { Text("Colour (hex)") }, singleLine = true)
                        }
                        Heading("Border")
                        BorderControls(controls, edit.border) { change(edit.copy(border = it)) }
                        Heading("Export size")
                        Chips(listOf("2048" to "2048 px", "4096" to "4096 px"), if (large) "4096" else "2048") { large = it == "4096" }
                        Text(
                            "Built on Negs and spektrafilm. Depth by Depth Anything V2 (Apache-2.0). Free software under GPL-3.0: github.com/headsplosion/negs-android",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                    "Print" -> if (edit.flag(c, "io.scan_film")) Text("Printing is skipped while scanning film directly.")
                    else Section(controls.lab("Print"), controls, c, edit, ::change, ::balance)
                    "Film" -> {
                        Dial("Grain amount (all channels)", edit.grain.toDouble(), 0.0, 3.0, 0.1, null) {
                            change(edit.copy(grain = it.toFloat()))
                        }
                        Section(controls.lab("Film"), controls, c, edit, ::change, ::balance)
                    }
                    else -> Section(controls.lab(tabs[tab]), controls, c, edit, ::change, ::balance)
                }
            }
        }
    }
}

/** Where the frame sits; x and y are fractions of the photo's size, as in the engine's `Crop`. */
private data class Crop(
    val ratio: Int = 0, val zoom: Float = 1f, val angle: Float = 0f, val x: Float = 0f, val y: Float = 0f,
    val vertical: Float = 0f, val horizontal: Float = 0f,
)

private val ratios = listOf(
    "Original" to 0f, "1:1" to 1f, "4:5" to 0.8f, "5:4" to 1.25f,
    "2:3" to 2f / 3f, "3:2" to 1.5f, "9:16" to 9f / 16f, "16:9" to 16f / 9f,
)

private fun wrap(angle: Float) = ((angle + 180f).mod(360f)) - 180f

/** The frame in photo pixels, and how far its centre may move: the same maths as `cut` in lib.rs. */
private class Frame(image: Bitmap, crop: Crop) {
    private val iw = image.width.toFloat()
    private val ih = image.height.toFloat()
    private val shape = ratios[crop.ratio].second.takeIf { it > 0f } ?: (iw / ih)
    private val c = abs(cos(Math.toRadians(crop.angle.toDouble()))).toFloat()
    private val s = abs(sin(Math.toRadians(crop.angle.toDouble()))).toFloat()
    val height = min(iw / (shape * c + s), ih / (shape * s + c)) / crop.zoom
    val width = height * shape
    val maxX = max(0f, (iw - width * c - height * s) / 2f) / iw
    val maxY = max(0f, (ih - width * s - height * c) / 2f) / ih
}

/** The photo moving, zooming and turning inside a frame of locked shape. */
@Composable
private fun CropEditor(image: Bitmap, crop: Crop, change: (Crop) -> Unit) {
    val current by rememberUpdatedState(crop)
    val send by rememberUpdatedState(change)
    val shape = Frame(image, Crop(ratio = crop.ratio)).let { it.width / it.height }
    Canvas(
        Modifier.aspectRatio(shape).clipToBounds().pointerInput(image) {
            detectTransformGestures { _, pan, zoom, turn ->
                val old = current
                val next = old.copy(zoom = (old.zoom * zoom).coerceIn(1f, 6f), angle = wrap(old.angle + turn))
                val frame = Frame(image, next)
                val k = frame.width / size.width
                val a = Math.toRadians(next.angle.toDouble())
                val dx = ((pan.x * cos(a) + pan.y * sin(a)) * k).toFloat() / image.width
                val dy = ((-pan.x * sin(a) + pan.y * cos(a)) * k).toFloat() / image.height
                send(next.copy(x = (old.x - dx).coerceIn(-frame.maxX, frame.maxX), y = (old.y - dy).coerceIn(-frame.maxY, frame.maxY)))
            }
        },
    ) {
        val frame = Frame(image, crop)
        val x = crop.x.coerceIn(-frame.maxX, frame.maxX)
        val y = crop.y.coerceIn(-frame.maxY, frame.maxY)
        val paint = Paint(Paint.FILTER_BITMAP_FLAG)
        withTransform({
            translate(size.width / 2f, size.height / 2f)
            rotate(crop.angle, Offset.Zero)
            scale(size.width / frame.width, size.width / frame.width, Offset.Zero)
            translate(-image.width * (0.5f + x), -image.height * (0.5f + y))
        }) {
            drawIntoCanvas { it.nativeCanvas.drawBitmap(image, perspective(image, crop.vertical, crop.horizontal), paint) }
        }
        // Rule of thirds, with a finer grid to judge straight lines by.
        val parts = if (crop.vertical != 0f || crop.horizontal != 0f) 6 else 3
        for (n in 1 until parts) {
            val line = Color.White.copy(alpha = 0.5f)
            drawLine(line, Offset(size.width * n / parts, 0f), Offset(size.width * n / parts, size.height))
            drawLine(line, Offset(0f, size.height * n / parts), Offset(size.width, size.height * n / parts))
        }
    }
}

/** Copy the picked photo to a file the engine can read, keeping its type. */
private fun Context.importPhoto(uri: Uri): File {
    val type = contentResolver.getType(uri)
    val extension = MimeTypeMap.getSingleton().getExtensionFromMimeType(type) ?: "jpg"
    require(extension !in listOf("heic", "heif", "avif", "webp")) { "$extension photos aren't supported yet. Use JPEG." }
    cacheDir.listFiles { f -> f.name.startsWith("source.") }?.forEach { it.delete() }
    val file = File(cacheDir, "source.$extension")
    contentResolver.openInputStream(uri)!!.use { input -> file.outputStream().use { input.copyTo(it) } }
    return file
}

/** A screen-sized bitmap, turned upright. */
private fun load(file: File, limit: Int = 1600): Bitmap = ImageDecoder.decodeBitmap(ImageDecoder.createSource(file)) { decoder, info, _ ->
    val long = maxOf(info.size.width, info.size.height)
    if (long > limit) decoder.setTargetSampleSize((long + limit - 1) / limit)
}

/** The engine reads plain files, so unpack the film data once per version. */
private fun filmData(context: Context): File {
    val version = context.packageManager.getPackageInfo(context.packageName, 0).longVersionCode
    val root = File(context.filesDir, "film-$version")
    val done = File(root, ".done")
    // Drop the copies earlier versions unpacked.
    context.filesDir.listFiles { f -> f.name.startsWith("film-") && f != root }?.forEach { it.deleteRecursively() }
    if (!done.exists()) {
        fun copy(path: String) {
            val children = context.assets.list(path).orEmpty()
            val target = File(root, path)
            if (children.isEmpty()) {
                target.parentFile?.mkdirs()
                context.assets.open(path).use { input -> target.outputStream().use { input.copyTo(it) } }
            } else children.forEach { copy("$path/$it") }
        }
        copy("data")
        done.writeText("ok")
    }
    return File(root, "data")
}

private fun Context.save(file: File) {
    val values = ContentValues().apply {
        put(MediaStore.Images.Media.DISPLAY_NAME, "nugs_${System.currentTimeMillis()}.jpg")
        put(MediaStore.Images.Media.MIME_TYPE, "image/jpeg")
        put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Nugs")
    }
    val uri = contentResolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values)!!
    contentResolver.openOutputStream(uri)!!.use { out -> file.inputStream().use { it.copyTo(out) } }
}
