package com.headsplosion.nugs

import android.graphics.Bitmap
import androidx.compose.foundation.Image
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.*
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import kotlin.math.max
import kotlin.math.min

/** How far into the preview you are; `pan` is in screen pixels. */
data class View(val zoom: Float = 1f, val pan: Offset = Offset.Zero)

/** `view` zoomed to `zoom` about `at` (from the box's centre), never leaving the picture. */
private fun View.to(zoom: Float, at: Offset, drag: Offset, box: IntSize, picture: Bitmap): View {
    val z = zoom.coerceIn(1f, 10f)
    val moved = (pan - at) * (z / this.zoom) + at + drag
    val fit = min(box.width.toFloat() / picture.width, box.height.toFloat() / picture.height)
    val x = max(0f, (picture.width * fit * z - box.width) / 2f)
    val y = max(0f, (picture.height * fit * z - box.height) / 2f)
    return View(z, Offset(moved.x.coerceIn(-x, x), moved.y.coerceIn(-y, y)))
}

/** The developed photo: pinch to zoom, drag to look around, double tap to jump in and out. */
@Composable
fun ZoomImage(picture: Bitmap, view: View, mark: Offset? = null, tap: ((Offset) -> Unit)? = null, change: (View) -> Unit) {
    // The preview is replaced as settings change; the gestures read the newest.
    val image by rememberUpdatedState(picture)
    val current by rememberUpdatedState(view)
    val send by rememberUpdatedState(change)
    val onTap by rememberUpdatedState(tap)
    Box(
        Modifier.fillMaxSize().clipToBounds()
            .pointerInput(Unit) {
                detectTransformGestures { centroid, drag, zoom, _ ->
                    val at = centroid - Offset(size.width / 2f, size.height / 2f)
                    send(current.to(current.zoom * zoom, at, drag, size, image))
                }
            }
            .pointerInput(Unit) {
                detectTapGestures(onTap = { tapped ->
                    // Back through the zoom, then to a fraction of the picture.
                    val centre = Offset(size.width / 2f, size.height / 2f)
                    val local = centre + (tapped - centre - current.pan) / current.zoom
                    val fit = min(size.width.toFloat() / image.width, size.height.toFloat() / image.height)
                    val shown = Offset(image.width * fit, image.height * fit)
                    val inside = (local - (Offset(size.width.toFloat(), size.height.toFloat()) - shown) / 2f)
                    val fraction = Offset(inside.x / shown.x, inside.y / shown.y)
                    if (fraction.x in 0f..1f && fraction.y in 0f..1f) onTap?.invoke(fraction)
                }, onDoubleTap = { tap ->
                    val at = tap - Offset(size.width / 2f, size.height / 2f)
                    send(if (current.zoom > 1.2f) View() else current.to(4f, at, Offset.Zero, size, image))
                })
            },
    ) {
        Image(
            picture.asImageBitmap(), null,
            Modifier.fillMaxSize().graphicsLayer {
                scaleX = view.zoom
                scaleY = view.zoom
                translationX = view.pan.x
                translationY = view.pan.y
            },
        )
        if (mark != null) androidx.compose.foundation.Canvas(
            Modifier.fillMaxSize().graphicsLayer {
                scaleX = view.zoom
                scaleY = view.zoom
                translationX = view.pan.x
                translationY = view.pan.y
            },
        ) {
            val fit = min(size.width / picture.width, size.height / picture.height)
            val shown = Offset(picture.width * fit, picture.height * fit)
            val at = (Offset(size.width, size.height) - shown) / 2f + Offset(mark.x * shown.x, mark.y * shown.y)
            val line = 2.dp.toPx() / view.zoom
            drawCircle(Color.White, 22.dp.toPx() / view.zoom, at, style = androidx.compose.ui.graphics.drawscope.Stroke(line))
            drawCircle(Color(0xFFD9482F), 3.dp.toPx() / view.zoom, at)
        }
        if (view.zoom > 1.01f) Surface(
            Modifier.align(Alignment.TopEnd),
            color = MaterialTheme.colorScheme.surface.copy(alpha = 0.7f),
        ) { Text("%.1f×".format(view.zoom), Modifier.padding(horizontal = 8.dp, vertical = 2.dp)) }
    }
}
