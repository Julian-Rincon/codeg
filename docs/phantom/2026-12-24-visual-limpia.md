# Visual limpia (rama `phantom/visual-limpia`, sobre `phantom/v0.59.0`)

Dirección: banco de trabajo plano y silencioso. La izquierda responde «quién me
necesita», el centro es la conversación con aire y la derecha una sola tarjeta de
estado. Colores de los temas `phantom` y `nexus` sin cambios; solo variables
derivadas. Referencia estructural: un video sobre T3 Code. No se copió código,
iconos ni marca.

## Etapas (un commit cada una)

1. Base: `src/app/phantom-visual.css` (bordes casi invisibles, superficies planas,
   cifras tabulares), limitada a `phantom` y `nexus`.
2. Barra izquierda: cuatro accesos en una línea (Bandeja, Activo, Agenda,
   Buscar), rutas en una fila de iconos, asistentes en cuadrícula de 4 columnas
   con vuelta a la lista completa.
3. Panel derecho (detalles de sesión): tarjeta continua con abrir en,
   automatizaciones con interruptor, cuota y contexto.
4. Conversación, compositor y barra de estado.
5. Vacíos, carga, error, foco de teclado, movimiento reducido.

## Reglas

- Datos reales de las piezas existentes. CPU, memoria y disco no existen ni en la
  barra de estado ni en el backend: no se muestran.
- Nada se quita: lo que se mueve sigue accesible.
- Cambios en archivos propios (`components/phantom/*`, `phantom-visual.css`) para
  que las fusiones con Codeg sean fáciles.
- Capturas con datos inventados (API simulada en el navegador), nunca la base real.
