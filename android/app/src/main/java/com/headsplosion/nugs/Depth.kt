package com.headsplosion.nugs

import ai.onnxruntime.OnnxTensor
import ai.onnxruntime.OrtEnvironment
import ai.onnxruntime.OrtSession
import android.content.Context
import android.graphics.Bitmap
import android.graphics.Color
import java.io.File
import java.nio.FloatBuffer
import kotlin.math.sqrt

/** How near each part of a photo is, 0 (far) to 255 (near), `size` × `size`. */
class DepthMap(val size: Int, val near: ByteArray) {
    /** The share of the picture about as near as the point (x, y), given as fractions. */
    fun share(x: Float, y: Float): Float {
        val at = near[(y * size).toInt().coerceIn(0, size - 1) * size + (x * size).toInt().coerceIn(0, size - 1)].toInt() and 255
        return near.count { kotlin.math.abs((it.toInt() and 255) - at) < 20 }.toFloat() / near.size
    }

    /** A starting aperture: a small subject gets a wider one. */
    fun suggest(x: Float, y: Float): Float = (1.4f + 5f * sqrt(share(x, y))).coerceIn(1.4f, 5.6f)

    fun save(file: File) {
        val pixels = IntArray(near.size) { val v = near[it].toInt() and 255; Color.rgb(v, v, v) }
        val bitmap = Bitmap.createBitmap(pixels, size, size, Bitmap.Config.ARGB_8888)
        file.outputStream().use { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }
    }
}

/** Depth Anything V2 (small, Apache-2.0) through ONNX Runtime, run on the phone. */
object Depth {
    private const val SIZE = 518
    private var session: OrtSession? = null

    private fun session(context: Context): OrtSession {
        session?.let { return it }
        // The runtime reads a file, so unpack the model once per version.
        val version = context.packageManager.getPackageInfo(context.packageName, 0).longVersionCode
        val file = File(context.filesDir, "depth-$version.onnx")
        if (!file.exists()) {
            context.filesDir.listFiles { f -> f.name.startsWith("depth-") }?.forEach { it.delete() }
            val partial = File(context.filesDir, "depth.part")
            context.assets.open("depth.onnx").use { input -> partial.outputStream().use { input.copyTo(it) } }
            partial.renameTo(file)
        }
        val options = OrtSession.SessionOptions().apply { setIntraOpNumThreads(4) }
        return OrtEnvironment.getEnvironment().createSession(file.path, options).also { session = it }
    }

    /** Estimates the depth of `photo`; takes a few seconds. */
    fun estimate(context: Context, photo: Bitmap): DepthMap {
        val ort = session(context)
        // The decoder's bitmaps live in graphics memory; pixels can only be read from a copy.
        val soft = photo.copy(Bitmap.Config.ARGB_8888, false)
        val small = Bitmap.createScaledBitmap(soft, SIZE, SIZE, true)
        soft.recycle()
        val pixels = IntArray(SIZE * SIZE)
        small.getPixels(pixels, 0, SIZE, 0, 0, SIZE, SIZE)
        val mean = floatArrayOf(0.485f, 0.456f, 0.406f)
        val spread = floatArrayOf(0.229f, 0.224f, 0.225f)
        val input = FloatArray(3 * SIZE * SIZE)
        for (i in pixels.indices) {
            val p = pixels[i]
            val rgb = floatArrayOf(Color.red(p) / 255f, Color.green(p) / 255f, Color.blue(p) / 255f)
            for (c in 0..2) input[c * SIZE * SIZE + i] = (rgb[c] - mean[c]) / spread[c]
        }
        val env = OrtEnvironment.getEnvironment()
        val raw = FloatArray(SIZE * SIZE)
        OnnxTensor.createTensor(env, FloatBuffer.wrap(input), longArrayOf(1, 3, SIZE.toLong(), SIZE.toLong())).use { tensor ->
            ort.run(mapOf(ort.inputNames.first() to tensor)).use { result ->
                @Suppress("UNCHECKED_CAST")
                val out = result[0].value as Array<Array<FloatArray>>
                for (y in 0 until SIZE) out[0][y].copyInto(raw, y * SIZE)
            }
        }
        // Stretch between the 2nd and 98th percentile, so a few outliers don't squash the rest.
        val sorted = raw.sortedArray()
        val low = sorted[(sorted.size * 0.02).toInt()]
        val high = sorted[(sorted.size * 0.98).toInt()]
        val range = (high - low).coerceAtLeast(1e-6f)
        return DepthMap(SIZE, ByteArray(raw.size) { (((raw[it] - low) / range).coerceIn(0f, 1f) * 255f).toInt().toByte() })
    }
}
