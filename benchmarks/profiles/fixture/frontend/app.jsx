import React from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
const html = renderToStaticMarkup(<strong>front-seed</strong>)
if (typeof document !== 'undefined') document.querySelector('#app').innerHTML = html
export default html
